//! Lets ssh in a sandbox that closes `~/.ssh` find the servers the person knows.
//!
//! The call gets a scrambled copy of the known servers, and a folder at the front of
//! its `PATH` with an `ssh` that points the real ssh to the copy. Git and rsync start
//! ssh through `PATH`, so they use it too.
//!
//! This is a convenience, not a check. AFT's agent compares every login with its own
//! list, so the command gains no signature by changing or avoiding these files.

use super::caller::ProcessIdentity;
use super::known_hosts::KnownHosts;
use super::trusted_binary::TrustedBinary;
use std::ffi::{OsStr, OsString};
use std::io;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

/// The folder with the starters, inside the call's control folder.
pub(crate) const FOLDER: &str = "bin";

/// In the call's temporary folder: one byte for each program that a starter gave the
/// copy. The command can change this file, so it decides only what AFT's reply says.
const STARTS: &str = ".aft-ssh-starts";

/// The files of one call. They are removed when the call ends.
pub struct Starter {
    folder: PathBuf,
    copy: PathBuf,
    programs: Vec<PathBuf>,
    /// The real ssh, as the starter names it.
    ssh: String,
    /// The text that the starter passes after `-o`.
    option: String,
    starts: PathBuf,
    /// The ssh processes with the copy that got as far as AFT's agent.
    at_agent: Mutex<Vec<ProcessIdentity>>,
}

impl Starter {
    /// Call this before the command starts. `temp` is a folder that the command can
    /// write. `copying` holds the programs that start `ssh` by its full path but pass
    /// `-o` on to it, such as scp.
    ///
    /// Without a starter, ssh behaves as if it didn't exist.
    pub(crate) fn write(
        control: &Path,
        temp: &Path,
        known_hosts: &KnownHosts,
        ssh: &TrustedBinary,
        copying: &[(&str, TrustedBinary)],
    ) -> Option<Self> {
        let control = control.canonicalize().ok()?;
        let folder = control.join(FOLDER);
        std::env::join_paths([&folder]).ok()?;
        let copy = control.join("known_hosts");
        let programs = std::iter::once(("ssh", ssh))
            .chain(copying.iter().map(|(name, binary)| (*name, binary)))
            .map(|(name, binary)| Some((folder.join(name), binary.path().to_str()?)))
            .collect::<Option<Vec<_>>>()?;
        let starter = Self {
            option: known_hosts_option(&copy)?,
            programs: programs.iter().map(|(path, _)| path.clone()).collect(),
            ssh: ssh.path().to_str()?.to_owned(),
            starts: temp.join(STARTS),
            at_agent: Mutex::default(),
            folder,
            copy,
        };
        let starts = starter.starts.to_str()?;
        let install = || -> io::Result<()> {
            let (copy, left_out) = known_hosts.scrambled_copy()?;
            if left_out > 0 {
                crate::slog_debug!("{left_out} known-hosts lines are not in the sandboxed copy");
            }
            crate::private_storage::write(&starter.copy, copy)?;
            set_mode(&starter.copy, 0o400)?;
            crate::private_storage::create_dir(&starter.folder)?;
            for (path, program) in &programs {
                let script = script(program, &starter.option, starts);
                crate::private_storage::write_executable(path, script.as_bytes())?;
                set_mode(path, 0o500)?;
            }
            Ok(())
        };
        if let Err(error) = install() {
            crate::slog_debug!("sandboxed ssh gets no known servers: {error}");
            starter.remove();
            return None;
        }
        Some(starter)
    }

    /// The files that the command may read, but must not change.
    pub(crate) fn files(&self) -> impl Iterator<Item = &Path> {
        std::iter::once(&self.copy)
            .chain(&self.programs)
            .map(PathBuf::as_path)
    }

    /// `path` with the starters before every other program.
    pub(crate) fn first_on(&self, path: &OsStr) -> Option<OsString> {
        let entries = std::iter::once(self.folder.clone()).chain(std::env::split_paths(path));
        std::env::join_paths(entries).ok()
    }

    /// Undoes what the starter did to an ssh command line, so that an approval shows
    /// what the call typed. A command line that the starter didn't write exactly like
    /// this stays complete: the person must see every option that AFT didn't add.
    pub(crate) fn typed_command(&self, mut argv: Vec<String>) -> Vec<String> {
        if matches!(argv.as_slice(), [program, flag, option, ..]
            if *program == self.ssh && flag == "-o" && *option == self.option)
        {
            argv.splice(..3, ["ssh".to_owned()]);
        }
        argv
    }

    /// AFT's agent calls this when an ssh asks it for something.
    pub(crate) fn reached_agent(&self, process: ProcessIdentity, argv: &[String]) {
        let mut at_agent = self.at_agent.lock().unwrap_or_else(|p| p.into_inner());
        if argv.contains(&self.option) && !at_agent.contains(&process) {
            at_agent.push(process);
        }
    }

    /// Whether a program with the copy didn't get as far as AFT's agent. ssh checks the
    /// server before it asks the agent, so a refused server is one of the reasons.
    pub(crate) fn one_missed_agent(&self) -> bool {
        let started = std::fs::symlink_metadata(&self.starts)
            .ok()
            .filter(std::fs::Metadata::is_file)
            .map_or(0, |metadata| metadata.len());
        let at_agent = self.at_agent.lock().unwrap_or_else(|p| p.into_inner());
        started > at_agent.len() as u64
    }

    pub(crate) fn remove(&self) {
        for file in self.files() {
            let _ = std::fs::remove_file(file);
        }
        let _ = std::fs::remove_dir(&self.folder);
    }
}

fn set_mode(path: &Path, mode: u32) -> io::Result<()> {
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))
}

/// The option that names `copy`, or `None` if ssh can't read this path back.
///
/// ssh splits the value into words, then expands `%` and `${`. It has no escape for
/// `${`.
fn known_hosts_option(copy: &Path) -> Option<String> {
    let path = copy.to_str()?;
    if path.contains("${") || path.contains(char::is_control) {
        return None;
    }
    let path = path
        .replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace('%', "%%");
    Some(format!("UserKnownHostsFile=\"{path}\""))
}

/// A call that names its own list or configuration file runs unchanged, because an
/// option on the command line would win over that configuration file. The patterns
/// may match too much: then the program runs as it would without a starter.
///
/// For a jump host, ssh starts a second ssh without the copy, so a failure there says
/// nothing about the person's list. Such a start isn't counted in `starts`.
///
/// `exec` keeps the process id and makes the process the real program, which is what
/// AFT's agent checks.
fn script(program: &str, option: &str, starts: &str) -> String {
    let program = quote(program);
    let any_case = |name: &str| {
        name.chars()
            .map(|c| format!("[{}{}]", c.to_ascii_uppercase(), c.to_ascii_lowercase()))
            .collect::<String>()
    };
    format!(
        "#!/bin/sh\n\
         _aft_jump=\n\
         for _aft_argument do\n\
         case $_aft_argument in\n\
         -F*|-[!o-]*F*|*{own_list}*) exec {program} \"$@\" ;;\n\
         -J*|-[!o-]*J*|*{jump}*) _aft_jump=1 ;;\n\
         esac\n\
         done\n\
         [ \"$_aft_jump\" ] || printf . 2>/dev/null >>{starts}\n\
         exec {program} -o {option} \"$@\"\n",
        own_list = any_case("UserKnownHostsFile"),
        jump = any_case("ProxyJump"),
        starts = quote(starts),
        option = quote(option),
    )
}

fn quote(text: &str) -> String {
    format!("'{}'", text.replace('\'', "'\\''"))
}

#[cfg(test)]
mod tests {
    use super::super::known_hosts::{test_key, KnownHosts};
    use super::super::statement::quote_argv;
    use super::*;
    use base64::Engine;
    use std::process::Command;

    fn scratch() -> tempfile::TempDir {
        let scratch = crate::test_support::manifest_dir().join("../../target/scratch");
        std::fs::create_dir_all(&scratch).unwrap();
        tempfile::tempdir_in(scratch.canonicalize().unwrap()).unwrap()
    }

    fn known_hosts(root: &Path, text: &str) -> KnownHosts {
        std::fs::create_dir_all(root.join(".ssh")).unwrap();
        std::fs::write(root.join(".ssh/known_hosts"), text).unwrap();
        KnownHosts::read(root, &crate::sandbox_spawn::SpawnPlan::Unsandboxed)
    }

    fn ssh() -> TrustedBinary {
        super::super::trusted_binary::verify_path_for_plan(
            Path::new("/usr/bin/ssh"),
            unsafe { libc::geteuid() },
            &crate::sandbox_spawn::SpawnPlan::Unsandboxed,
            super::super::refusal::Program::Ssh,
        )
        .unwrap()
    }

    fn starter(root: &Path, control: &Path) -> Option<Starter> {
        std::fs::create_dir_all(control).unwrap();
        let known_hosts = known_hosts(root, "");
        Starter::write(control, root, &known_hosts, &ssh(), &[("scp", ssh())])
    }

    /// Runs the starter script for a program that prints its name and arguments. The
    /// script counts its starts in the file `starts` below `root`.
    fn run_script(root: &Path, args: &[&str]) -> Vec<String> {
        let program = root.join("real program's");
        std::fs::write(&program, "#!/bin/sh\nprintf '%s\\n' \"$$\" \"$@\"\n").unwrap();
        set_mode(&program, 0o700).unwrap();
        let path = root.join("starter");
        let starts = root.join("starts of 'this' call");
        let script = script(
            program.to_str().unwrap(),
            "OPTION=\"a b\"",
            starts.to_str().unwrap(),
        );
        std::fs::write(&path, script).unwrap();
        let child = Command::new("/bin/sh")
            .arg(&path)
            .args(args)
            .stdout(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let pid = child.id().to_string();
        let output = child.wait_with_output().unwrap();
        assert!(output.status.success());
        let mut lines = String::from_utf8(output.stdout)
            .unwrap()
            .lines()
            .map(str::to_owned)
            .collect::<Vec<_>>();
        assert_eq!(lines.remove(0), pid, "the starter must become the program");
        lines
    }

    #[test]
    fn the_starter_adds_its_option_unless_the_call_names_a_list_or_configuration() {
        let root = scratch();
        for args in [
            &["host"][..],
            &[],
            &["-p", "22", "a@host", "echo 'it''s'", "", "*"],
            &["-oForwardAgent=no", "host"],
            &["-o", "StrictHostKeyChecking=yes", "host"],
            &["--", "host"],
        ] {
            let expected = [&["-o", "OPTION=\"a b\""][..], args].concat();
            assert_eq!(run_script(root.path(), args), expected, "{args:?}");
        }
        let starts = || std::fs::read(root.path().join("starts of 'this' call")).unwrap();
        assert_eq!(starts(), b"......");
        for args in [
            &["-J", "jump", "host"][..],
            &["-4Jjump", "host"],
            &["-oproxyjump=jump", "host"],
        ] {
            let expected = [&["-o", "OPTION=\"a b\""][..], args].concat();
            assert_eq!(run_script(root.path(), args), expected, "{args:?}");
        }
        for args in [
            &["-F", "config", "host"][..],
            &["-Fconfig", "host"],
            &["-4vF", "config", "host"],
            &["-o", "UserKnownHostsFile=own", "host"],
            &["-ouserknownhostsfile own", "host"],
            &["host", "-o", "USERKNOWNHOSTSFILE=own"],
        ] {
            assert_eq!(run_script(root.path(), args), args, "{args:?}");
        }
        assert_eq!(starts(), b"......", "only a start with the copy counts");
    }

    #[test]
    fn a_program_that_missed_the_agent_is_noticed() {
        let root = scratch();
        let starter = starter(root.path(), &root.path().join("control")).unwrap();
        let process = |pid| ProcessIdentity { pid, start_time: 1 };
        let with_copy = ["ssh".to_owned(), "-o".into(), starter.option.clone()];
        let start = |bytes| std::fs::write(root.path().join(STARTS), bytes).unwrap();
        assert!(!starter.one_missed_agent());
        start(".");
        assert!(starter.one_missed_agent());
        starter.reached_agent(process(1), &["ssh".to_owned()]);
        assert!(starter.one_missed_agent(), "that ssh has no copy");
        for _ in 0..2 {
            starter.reached_agent(process(2), &with_copy);
        }
        assert!(!starter.one_missed_agent());
        start("..");
        assert!(starter.one_missed_agent());
        starter.reached_agent(process(3), &with_copy);
        assert!(!starter.one_missed_agent());
    }

    #[test]
    fn a_starter_folder_comes_first_and_disappears_with_the_call() {
        let root = scratch();
        let control = root.path().join("control");
        let starter = starter(root.path(), &control).unwrap();
        let path = starter.first_on(OsStr::new("/usr/bin::/bin")).unwrap();
        assert_eq!(
            path.to_str().unwrap(),
            format!("{}:/usr/bin::/bin", control.join("bin").display())
        );
        assert_eq!(
            starter.files().collect::<Vec<_>>(),
            [
                control.join("known_hosts"),
                control.join("bin/ssh"),
                control.join("bin/scp")
            ]
        );
        for file in starter.files() {
            assert!(file.metadata().unwrap().permissions().readonly());
        }
        starter.remove();
        assert_eq!(std::fs::read_dir(&control).unwrap().count(), 0);
    }

    #[test]
    fn a_path_that_ssh_or_a_shell_cannot_take_gets_no_starter() {
        let root = scratch();
        for name in ["a${HOME}", "a:b", "a\nb"] {
            let control = root.path().join(name);
            assert!(starter(root.path(), &control).is_none(), "{name:?}");
            assert_eq!(std::fs::read_dir(&control).unwrap().count(), 0, "{name:?}");
        }
    }

    #[test]
    fn only_the_command_line_of_this_starter_is_shown_as_typed() {
        let root = scratch();
        let starter = starter(root.path(), &root.path().join("control")).unwrap();
        let (program, option) = (starter.ssh.clone(), starter.option.clone());
        let argv = |args: &[&str]| args.iter().map(|arg| arg.to_string()).collect::<Vec<_>>();
        assert_eq!(
            starter.typed_command(argv(&[&program, "-o", &option, "-v", "a@host", "a b"])),
            ["ssh", "-v", "a@host", "a b"]
        );
        // Only the starter's own option disappears, not a second one.
        assert_eq!(
            starter.typed_command(argv(&[&program, "-o", &option, "-o", &option, "host"])),
            ["ssh", "-o", &option, "host"]
        );
        let other = option.replace("known_hosts", "known_hostS");
        let spaced = format!("{option} ");
        for shown in [
            argv(&["ssh", "host"]),
            argv(&["ssh", "-o", &option, "host"]),
            argv(&[&program, "host"]),
            argv(&[&program, "-o", &other, "host"]),
            argv(&[&program, "-o", &spaced, "host"]),
            argv(&[&program, "-v", "-o", &option, "host"]),
            argv(&[&program, "host", "-o", &option]),
            argv(&[&program, &format!("-o{option}"), "host"]),
            argv(&[&program, "-o"]),
            argv(&[]),
        ] {
            assert_eq!(starter.typed_command(shown.clone()), shown);
        }
    }

    #[test]
    fn the_command_limit_counts_only_what_is_shown() {
        let root = scratch();
        let starter = starter(root.path(), &root.path().join("control")).unwrap();
        let typed = |length: usize| {
            starter.typed_command(vec![
                starter.ssh.clone(),
                "-o".into(),
                starter.option.clone(),
                "x".repeat(length),
            ])
        };
        let longest = 2048 - "ssh ".len();
        assert_eq!(quote_argv(&typed(longest)).unwrap().len(), 2048);
        assert!(quote_argv(&typed(longest + 1)).is_err());
    }

    #[test]
    fn files_left_after_a_stop_do_not_keep_their_task() {
        use crate::bash_background::persistence::{allocate_task_layout, delete_resolved_task};
        let root = scratch();
        let task = allocate_task_layout(&root.path().join("store"), "session").unwrap();
        starter(root.path(), &task.paths.control_dir).unwrap();
        assert!(task.paths.control_dir.join("bin/ssh").exists());
        delete_resolved_task(&task).unwrap();
        assert!(!task.paths.control_dir.exists());
    }

    /// Connects the real ssh to a real sshd, up to the login, which has no key. `-F`
    /// keeps ssh away from the configuration of the account that runs the tests.
    fn connect(root: &Path, control: &str, line: impl Fn(&str) -> String) -> String {
        let host_key = root.join("host_key");
        if !host_key.exists() {
            let status = Command::new("ssh-keygen")
                .args(["-q", "-t", "ed25519", "-N", "", "-f"])
                .arg(&host_key)
                .status()
                .unwrap();
            assert!(status.success());
            std::fs::write(
                root.join("sshd_config"),
                format!("HostKey \"{}\"\nUsePAM no\n", host_key.display()),
            )
            .unwrap();
        }
        let public = std::fs::read_to_string(root.join("host_key.pub")).unwrap();
        let known = known_hosts(root, &line(public.trim_end()));
        let control = root.join(control);
        std::fs::create_dir_all(&control).unwrap();
        let starter = Starter::write(&control, root, &known, &ssh(), &[]).unwrap();
        let output = Command::new("/usr/bin/ssh")
            .args(["-F", "/dev/null", "-o", &starter.option])
            .args([
                "-o",
                "GlobalKnownHostsFile=/dev/null",
                "-o",
                "BatchMode=yes",
            ])
            .args(["-o", "IdentityFile=none", "-o", "IdentityAgent=none", "-o"])
            .arg(format!(
                "ProxyCommand=/usr/sbin/sshd -i -e -f {}",
                quote(root.join("sshd_config").to_str().unwrap())
            ))
            .arg("server.test")
            .output()
            .unwrap();
        starter.remove();
        String::from_utf8_lossy(&output.stderr).into_owned()
    }

    #[test]
    fn openssh_reads_the_copy_and_refuses_what_it_must() {
        let root = scratch();
        let root = root.path();
        // ssh trusted the server, because it went on to the login.
        for folder in [
            "plain", "a b", "100%h", "a\"b", "a'b", "a\\b", "a\\\"b", "$HOME #",
        ] {
            let output = connect(root, folder, |key| format!("Server.test {key}"));
            assert!(output.contains("Permission denied"), "{folder}: {output}");
        }
        let output = connect(root, "pattern", |key| format!("*.test {key}"));
        assert!(output.contains("Host key verification failed"), "{output}");
        assert!(!output.contains("REVOKED"), "{output}");
        let output = connect(root, "revoked", |key| {
            format!("server.test {key}\n@revoked *.elsewhere.test {key}")
        });
        assert!(output.contains("REVOKED HOST KEY"), "{output}");
        assert!(!output.contains("Permission denied"), "{output}");
        let (_, other) = test_key(3);
        let other = base64::engine::general_purpose::STANDARD.encode(other);
        let output = connect(root, "changed", |_| {
            format!("server.test ssh-ed25519 {other}")
        });
        assert!(output.contains("Host key verification failed"), "{output}");
    }
}
