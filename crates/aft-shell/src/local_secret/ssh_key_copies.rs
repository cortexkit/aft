//! Public halves of the keys that a command names, for a sandbox that closes `~/.ssh`.
//!
//! With `-i` and `IdentitiesOnly`, ssh uses only those keys of an agent whose public
//! half it can read. So the call gets a copy of `~/.ssh/<name>.pub` for each `<name>`
//! in its own text. It learns no name and no key that it didn't name.
//!
//! The copies decide nothing. AFT's agent offers and signs only what it would without
//! them, so the command gains nothing by changing one.

use super::known_hosts::is_writable_for_call;
use crate::sandbox_spawn::SpawnPlan;
use std::io;
use std::path::{Path, PathBuf};

#[cfg(unix)]
#[path = "ssh_key_copies/unix.rs"]
mod platform;
#[cfg(windows)]
#[path = "ssh_key_copies/windows.rs"]
mod platform;

/// Every name costs a look at the disk before the command starts.
const MAX_NAMES: usize = 8;
const MAX_FILE_BYTES: usize = 16 * 1024;

/// A public key that the call may read.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct NamedKey {
    /// The file name in `~/.ssh`, without `.pub`.
    pub(crate) name: String,
    /// The key file that the call named.
    pub(crate) file: PathBuf,
    /// The algorithm and the key, without the comment.
    pub(crate) public: String,
}

/// Call this before the command starts. `plan` decides which files count, as for the
/// known servers.
pub(crate) fn named_in(command: &str, home: &Path, plan: &SpawnPlan) -> Vec<NamedKey> {
    let folder = home.join(".ssh");
    // An unknown home folder would make this path relative to the daemon's working
    // folder. ssh expands a `%` in it, so AFT couldn't recognize the key file again.
    if !folder.is_absolute() || !folder.to_str().is_some_and(|text| !text.contains('%')) {
        return Vec::new();
    }
    let Ok(real_folder) = folder.canonicalize() else {
        return Vec::new();
    };
    let strict_roots = plan.local_secret_strict_write_roots();
    names(command)
        .into_iter()
        .filter_map(|name| {
            let path = real_folder.join(format!("{name}.pub"));
            if is_writable_for_call(&path, strict_roots.as_deref()) {
                return None;
            }
            let public = read_public_key(&path)
                .inspect_err(|error| {
                    crate::slog_debug!("a named ssh key gets no public copy: {error}")
                })
                .ok()?;
            Some(NamedKey {
                file: folder.join(&name),
                name,
                public,
            })
        })
        .collect()
}

/// The names in `.ssh/<name>`, each one once and without `.pub`. A name with other
/// characters, such as a pattern or a variable, is not one that the call spelled out.
fn names(command: &str) -> Vec<String> {
    let mut names = Vec::new();
    for (at, folder) in command.match_indices(".ssh") {
        if command[..at].ends_with(is_name_char) {
            continue;
        }
        let rest = &command[at + folder.len()..];
        let Some(rest) = rest.strip_prefix('/').or_else(|| {
            if cfg!(windows) {
                rest.strip_prefix('\\')
            } else {
                None
            }
        }) else {
            continue;
        };
        let end = rest.find(|c| !is_name_char(c)).unwrap_or(rest.len());
        let (name, after) = rest.split_at(end);
        let ends_here = after.is_empty()
            || after.starts_with(|c: char| c.is_whitespace() || "'\"`;&|()<>,:=".contains(c))
            || after.starts_with("\\\"")
            || after.starts_with("\\'");
        let name = name.strip_suffix(".pub").unwrap_or(name);
        if ends_here && !name.is_empty() && !names.iter().any(|known| known == name) {
            names.push(name.to_owned());
            if names.len() == MAX_NAMES {
                break;
            }
        }
    }
    names
}

fn is_name_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || "._@+-".contains(c)
}

fn read_public_key(path: &Path) -> io::Result<String> {
    let file = platform::open_regular(path)?;
    let text = aft_base::subc_config::read_bounded_config(file, MAX_FILE_BYTES)?;
    let mut lines = text
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with('#'));
    let (Some(line), None) = (lines.next(), lines.next()) else {
        return Err(io::Error::other("not one public key"));
    };
    // The line can hold anything. Write only what the parser understood.
    let mut key = ssh_key::PublicKey::from_openssh(line).map_err(io::Error::other)?;
    key.set_comment("");
    let line = key.to_openssh().map_err(io::Error::other)?;
    Ok(format!("{}\n", line.trim_end()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use base64::Engine;

    #[test]
    fn only_spelled_out_names_in_an_ssh_folder_count() {
        for (command, expected) in [
            ("ssh -i ~/.ssh/id_x host", &["id_x"][..]),
            (
                "ssh -i \"$HOME/.ssh/id.x\" -i/home/a/.ssh/b@c+d-e",
                &["id.x", "b@c+d-e"],
            ),
            ("GIT_SSH_COMMAND='ssh -i ~/.ssh/id_x' git fetch", &["id_x"]),
            ("sh -c \"ssh -i \\\"~/.ssh/id_x\\\" host\"", &["id_x"]),
            (
                "cd; ssh -oIdentityFile=.ssh/id_x h; cat ~/.ssh/id_x.pub",
                &["id_x"],
            ),
            (
                "cat ~/.ssh/id_* ~/.ssh/$KEY ~/.ssh/id_$KEY ~/.ssh/id_{a,b}",
                &[],
            ),
            ("cat ~/.ssh/keys/id_x ~/.ssh/.pub ~/.ssh/ my.ssh/id_x", &[]),
            ("ls ~/.ssh/a\\ b ~/.ssh/ä ~/.ssh/aä", &[]),
        ] {
            assert_eq!(names(command), expected, "{command}");
        }
        #[cfg(windows)]
        assert_eq!(
            names(r#"ssh -i "$env:USERPROFILE\.ssh\work" host"#),
            ["work"]
        );
        let many = (0..20).map(|n| format!("~/.ssh/k{n} ")).collect::<String>();
        assert_eq!(names(&many).len(), MAX_NAMES);
    }

    #[test]
    fn only_a_regular_file_with_one_public_key_gets_a_copy() {
        let home = tempfile::tempdir().unwrap();
        let folder = home.path().join(".ssh");
        std::fs::create_dir(&folder).unwrap();
        let (_, key) = super::super::known_hosts::test_key(1);
        let key = base64::engine::general_purpose::STANDARD.encode(key);
        let line = format!("ssh-ed25519 {key}");
        for (name, text) in [
            ("good", format!("# note\n{line} me at@home.test\n\n")),
            ("two", format!("{line}\n{line}\n")),
            ("other", "server secret-of-the-person\n".into()),
            ("wrong", format!("ssh-rsa {key}\n")),
            ("options", format!("command=\"x\" {line}\n")),
            ("large", format!("{line} {}\n", "x".repeat(MAX_FILE_BYTES))),
            ("empty", String::new()),
        ] {
            std::fs::write(folder.join(format!("{name}.pub")), text).unwrap();
        }
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(folder.join("good.pub"), folder.join("link.pub")).unwrap();
            let fifo = std::ffi::CString::new(folder.join("fifo.pub").to_str().unwrap()).unwrap();
            assert_eq!(unsafe { libc::mkfifo(fifo.as_ptr(), 0o600) }, 0);
        }
        std::fs::create_dir(folder.join("dir.pub")).unwrap();
        let good = NamedKey {
            name: "good".into(),
            file: folder.join("good"),
            public: format!("{line}\n"),
        };
        let plan = SpawnPlan::Unsandboxed;
        for command in [
            "~/.ssh/two ~/.ssh/other ~/.ssh/wrong ~/.ssh/options ~/.ssh/good",
            "~/.ssh/large ~/.ssh/empty ~/.ssh/link ~/.ssh/dir ~/.ssh/fifo ~/.ssh/none ~/.ssh/good",
        ] {
            let found = named_in(command, home.path(), &plan);
            assert_eq!(found, std::slice::from_ref(&good), "{command}");
        }
        assert!(named_in("~/.ssh/good", Path::new("relative"), &plan).is_empty());
        #[cfg(unix)]
        {
            let strict = super::super::trusted_binary::plan_for_test(
                crate::config::SandboxMode::Strict,
                home.path(),
            );
            assert!(named_in("~/.ssh/good", home.path(), &strict).is_empty());
        }
    }
}
