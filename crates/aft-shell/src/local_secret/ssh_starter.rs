//! Lets ssh in a sandbox that closes `~/.ssh` find the servers the person knows.
//!
//! The call gets a scrambled copy of the known servers, and a folder at the front of
//! its `PATH` with an `ssh` that points the real ssh to the copy. Programs that
//! start ssh through `PATH` use it too. AFT also sets `GIT_SSH` on Windows if the
//! call hasn't chosen a client, because Git for Windows puts its own programs first.
//!
//! For each key of `~/.ssh` that the call names, the starter also points ssh to a copy
//! of the public half. ssh then finds the key among those that AFT's agent offers.
//!
//! This is a convenience, not a check. AFT's agent compares every login with its own
//! list, and never reads the copies: it offers and signs only what it would without
//! them. So the command gains no signature by changing or avoiding these files.

use super::caller::ProcessIdentity;
use super::known_hosts::KnownHosts;
use super::ssh_key_copies::NamedKey;
use super::trusted_binary::TrustedBinary;
#[cfg(unix)]
use std::ffi::{OsStr, OsString};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

#[path = "ssh_starter/identity_args.rs"]
mod identity_args;
#[cfg(unix)]
#[path = "ssh_starter/unix.rs"]
mod platform;
#[cfg(windows)]
#[path = "ssh_starter/windows.rs"]
mod platform;
#[cfg(any(windows, test))]
#[path = "ssh_starter/windows_paths.rs"]
mod windows_paths;

/// The folder with the starters, inside the call's control folder.
const PROGRAMS: &str = "bin";
/// The folder with the public keys, beside the one with the starters.
const KEYS: &str = "keys";
/// What can be left in the control folder if AFT stops before the call ends.
pub(crate) const FOLDERS: [&str; 2] = [PROGRAMS, KEYS];

/// In the call's temporary folder: one byte for each program that a starter gave the
/// copy. The command can change this file, so it decides only what AFT's reply says.
const STARTS: &str = ".aft-ssh-starts";

/// The files of one call. They are removed when the call ends.
pub struct Starter {
    folder: PathBuf,
    copy: PathBuf,
    keys: Vec<KeyCopy>,
    programs: Vec<PathBuf>,
    /// The real ssh, as the starter names it.
    ssh: String,
    /// The text that the starter passes after `-o`.
    option: String,
    starts: PathBuf,
    /// The ssh processes with the copy that got as far as AFT's agent.
    at_agent: Mutex<Vec<ProcessIdentity>>,
}

/// The public half of a key in `~/.ssh` that the call names.
#[cfg_attr(
    any(target_os = "linux", target_os = "macos"),
    derive(Clone, serde::Serialize, serde::Deserialize)
)]
struct KeyCopy {
    /// The file name in `~/.ssh`.
    name: String,
    copy: PathBuf,
    /// `copy`, as the starter passes it after `-i`.
    argument: String,
    /// Prepended copies use a distinct spelling so approvals can omit them
    /// without hiding an identity that replaced an argument in place.
    prepended: String,
    /// An absolute path in the client's own path syntax.
    original: String,
    /// The text after `-o` that names the key file itself.
    real: String,
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[derive(Clone, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct StarterSnapshot {
    folder: PathBuf,
    copy: PathBuf,
    keys: Vec<KeyCopy>,
    programs: Vec<PathBuf>,
    ssh: String,
    option: String,
    starts: PathBuf,
}

impl KeyCopy {
    /// `None` if ssh can't read one of the paths back. ssh looks for the file after `-i`
    /// before it expands `%`, so a path with `%` has no spelling that works there.
    fn new(control: &Path, key: &NamedKey, style: &PathStyle) -> Option<Self> {
        let copy = control.join(KEYS).join(format!("{}.pub", key.name));
        let argument = style.spell(&copy)?;
        option_text("IdentityFile", &argument)?;
        if argument.contains('%') {
            return None;
        }
        let (folder, file) = argument.rsplit_once('/')?;
        let prepended = format!("{folder}/./{file}");
        Some(Self {
            name: key.name.clone(),
            prepended,
            original: style.spell(&key.file)?,
            argument,
            real: style.identity_option(key)?,
            copy,
        })
    }

    fn is_copy(&self, value: &str) -> bool {
        self.argument == value || self.prepended == value
    }
}

impl Starter {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub(crate) fn snapshot(&self) -> StarterSnapshot {
        StarterSnapshot {
            folder: self.folder.clone(),
            copy: self.copy.clone(),
            keys: self.keys.clone(),
            programs: self.programs.clone(),
            ssh: self.ssh.clone(),
            option: self.option.clone(),
            starts: self.starts.clone(),
        }
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub(crate) fn from_snapshot(snapshot: StarterSnapshot, control: &Path) -> Option<Self> {
        let control = control.canonicalize().ok()?;
        if snapshot.folder != control.join(PROGRAMS)
            || snapshot.copy != control.join("known_hosts")
            || snapshot
                .programs
                .iter()
                .any(|path| path.parent() != Some(&snapshot.folder))
            || snapshot
                .keys
                .iter()
                .any(|key| key.copy.parent() != Some(&control.join(KEYS)))
        {
            return None;
        }
        Some(Self {
            folder: snapshot.folder,
            copy: snapshot.copy,
            keys: snapshot.keys,
            programs: snapshot.programs,
            ssh: snapshot.ssh,
            option: snapshot.option,
            starts: snapshot.starts,
            at_agent: Mutex::default(),
        })
    }

    /// Call this before the command starts. `temp` is a folder that the command can
    /// write. `copying` holds the programs that start `ssh` by its full path but pass
    /// `-o` and `-i` on to it, such as scp.
    ///
    /// Without a starter, ssh behaves as if it didn't exist.
    pub(crate) fn write(
        control: &Path,
        temp: &Path,
        known_hosts: &KnownHosts,
        ssh: &TrustedBinary,
        copying: &[(&str, TrustedBinary)],
        keys: &[NamedKey],
        #[cfg(windows)] launcher: &Path,
    ) -> Option<Self> {
        let control = control.canonicalize().ok()?;
        let folder = control.join(PROGRAMS);
        std::env::join_paths([&folder]).ok()?;
        let copy = control.join("known_hosts");
        let style = PathStyle::for_ssh(ssh.path());
        let programs = std::iter::once(("ssh", ssh))
            .chain(copying.iter().map(|(name, binary)| (*name, binary)))
            .map(|(name, binary)| {
                Some((
                    platform::executable(&folder, name),
                    platform::program_text(binary.path())?,
                    name,
                ))
            })
            .collect::<Option<Vec<_>>>()?;
        let keys = keys
            .iter()
            .filter_map(|key| Some((KeyCopy::new(&control, key, &style)?, key.public.as_str())))
            .collect::<Vec<_>>();
        let (keys, public_keys): (Vec<_>, Vec<_>) = keys.into_iter().unzip();
        let starter = Self {
            option: option_text("UserKnownHostsFile", &style.spell(&copy)?)?,
            keys,
            programs: programs
                .iter()
                .flat_map(|(path, _, _)| platform::program_files(path))
                .collect(),
            ssh: platform::program_text(ssh.path())?,
            starts: temp.join(STARTS),
            at_agent: Mutex::default(),
            folder,
            copy,
        };
        let starts = platform::program_text(&starter.starts)?;
        let install = || -> io::Result<()> {
            let (copy, left_out) = known_hosts.scrambled_copy()?;
            if left_out > 0 {
                crate::slog_debug!("{left_out} known-hosts lines are not in the sandboxed copy");
            }
            platform::write_data(&starter.copy, &copy)?;
            if !starter.keys.is_empty() {
                crate::private_storage::create_dir(&control.join(KEYS))?;
            }
            for (key, public) in starter.keys.iter().zip(&public_keys) {
                platform::write_data(&key.copy, public)?;
            }
            crate::private_storage::create_dir(&starter.folder)?;
            for (path, program, _name) in &programs {
                #[cfg(unix)]
                platform::install(
                    path,
                    _name,
                    program,
                    &starter.option,
                    &starts,
                    &starter.keys,
                )?;
                #[cfg(windows)]
                platform::install(path, program, &starter, &starts, launcher)?;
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
            .chain(self.keys.iter().map(|key| &key.copy))
            .chain(&self.programs)
            .map(PathBuf::as_path)
    }

    /// `path` with the starters before every other program.
    #[cfg(unix)]
    pub(crate) fn first_on(&self, path: &OsStr) -> Option<OsString> {
        let entries = std::iter::once(self.folder.clone()).chain(std::env::split_paths(path));
        std::env::join_paths(entries).ok()
    }

    /// The sandbox can traverse and execute the starter directory without being
    /// able to change its options or add a new program there.
    #[cfg(windows)]
    pub(crate) fn grants(&self) -> impl Iterator<Item = &Path> {
        [&self.folder, &self.copy]
            .into_iter()
            .map(PathBuf::as_path)
            .chain(self.keys.first().and_then(|key| key.copy.parent()))
    }

    #[cfg(windows)]
    pub(crate) fn executable(&self) -> PathBuf {
        platform::executable(&self.folder, "ssh")
    }

    /// Hide injected options and name the key files in place of their copies, so the
    /// approval shows the command as the shell passed it on.
    pub(crate) fn typed_command(&self, mut argv: Vec<String>) -> Vec<String> {
        let Some((_, mut typed)) = argv.split_first().filter(|(ssh, _)| **ssh == self.ssh) else {
            return argv;
        };
        if let [flag, option, rest @ ..] = typed {
            if flag == "-o" && *option == self.option {
                typed = rest;
            }
        }
        while let [flag, copy, rest @ ..] = typed {
            if flag != "-i" || !self.keys.iter().any(|key| key.prepended == *copy) {
                break;
            }
            typed = rest;
        }
        let additions = argv.len() - 1 - typed.len();
        if additions > 0 {
            argv.splice(..=additions, ["ssh".to_owned()]);
        }
        if identity_args::rewrite(&mut argv, false, |value| {
            let key = self.keys.iter().find(|key| key.is_copy(value))?;
            Some(key.original.clone())
        }) {
            argv[0] = "ssh".to_owned();
        }
        argv
    }

    /// The same command line with the key files themselves instead of their copies, so
    /// that `ssh -G` names the files that AFT can unlock. In the sandbox, ssh drops a
    /// closed file after `-i`, but not one in this option.
    pub(crate) fn with_key_files(&self, mut argv: Vec<String>) -> Vec<String> {
        identity_args::rewrite(&mut argv, true, |value| {
            let key = self.keys.iter().find(|key| key.is_copy(value))?;
            Some(key.real.clone())
        });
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
        if let Some(keys) = self.keys.first().and_then(|key| key.copy.parent()) {
            let _ = std::fs::remove_dir(keys);
        }
    }
}

struct PathStyle(#[cfg(windows)] windows_paths::Ssh);

impl PathStyle {
    fn for_ssh(_path: &Path) -> Self {
        Self(
            #[cfg(windows)]
            windows_paths::Ssh::for_program(_path.to_str().unwrap_or_default()),
        )
    }

    fn spell(&self, path: &Path) -> Option<String> {
        #[cfg(unix)]
        return Some(path.to_str()?.to_owned());
        #[cfg(windows)]
        return self.0.spell(path.to_str()?);
    }

    fn identity_option(&self, key: &NamedKey) -> Option<String> {
        #[cfg(unix)]
        return option_text("IdentityFile", &self.spell(&key.file)?);
        #[cfg(windows)]
        // AFT resolves this against the real home, not Git Bash's or MXC's.
        return option_text(
            "IdentityFile",
            &format!("~/.ssh/{}", key.file.file_name()?.to_str()?),
        );
    }
}

/// The option that names a file, or `None` if ssh can't read this path back.
///
/// ssh splits the value into words, then expands `%` and `${`. It has no escape for
/// `${`.
fn option_text(option: &str, path: &str) -> Option<String> {
    if path.contains("${") || path.contains(char::is_control) {
        return None;
    }
    let path = path
        .replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace('%', "%%");
    Some(format!("{option}=\"{path}\""))
}

#[cfg(all(test, unix))]
mod tests {
    use super::super::known_hosts::{test_key, KnownHosts};
    use super::super::statement::quote_argv;
    use super::platform::{quote, script, set_mode};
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
        Starter::write(control, root, &known_hosts, &ssh(), &[("scp", ssh())], &[])
    }

    /// Runs the starter script for a program that prints its name and arguments. The
    /// script counts its starts in the file `starts` below `root`.
    fn run_script(root: &Path, args: &[&str]) -> Vec<String> {
        run_script_with(root, &[], args)
    }

    fn run_script_with(root: &Path, keys: &[KeyCopy], args: &[&str]) -> Vec<String> {
        run_script_for("ssh", root, keys, args)
    }

    fn run_script_for(name: &str, root: &Path, keys: &[KeyCopy], args: &[&str]) -> Vec<String> {
        let program = root.join("real program's");
        std::fs::write(&program, "#!/bin/sh\nprintf '%s\\000' \"$$\" \"$@\"\n").unwrap();
        set_mode(&program, 0o700).unwrap();
        let path = root.join("starter");
        let starts = root.join("starts of 'this' call");
        let script = script(
            name,
            program.to_str().unwrap(),
            "OPTION=\"a b\"",
            starts.to_str().unwrap(),
            keys,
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
        let output = String::from_utf8(output.stdout).unwrap();
        let mut words = output.strip_suffix('\0').unwrap().split('\0');
        assert_eq!(
            words.next(),
            Some(pid.as_str()),
            "the starter must become the program"
        );
        words.map(str::to_owned).collect()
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

    fn named(root: &Path, names: &[&str]) -> Vec<NamedKey> {
        names
            .iter()
            .map(|name| NamedKey {
                name: (*name).to_owned(),
                file: root.join(".ssh").join(name),
                public: format!("public {name}\n"),
            })
            .collect()
    }

    #[test]
    fn the_starter_replaces_each_identified_home_key_in_place() {
        let root = scratch();
        let keys = named(root.path(), &["id_x", "b"])
            .iter()
            .map(|key| KeyCopy::new(root.path(), key, &PathStyle()).unwrap())
            .collect::<Vec<_>>();
        let [x, b] = [0, 1].map(|n| keys[n].argument.as_str());
        let absolute = keys[0].original.as_str();
        let b_extra = keys[1].prepended.as_str();
        let x_extra = keys[0].prepended.as_str();
        let args_with_joined = format!("-vi{x}");
        let option = ["-o", "OPTION=\"a b\""];
        for (args, expected) in [
            (&["-i", absolute, "host"][..], &["-i", x, "host"][..]),
            (&["host", "-i", absolute], &["host", "-i", x]),
            (
                &["host", "-v", "-i", absolute, "cmd", "-i", absolute],
                &["host", "-v", "-i", x, "cmd", "-i", absolute],
            ),
            (
                &["-p", "22", "host", "-vi", absolute],
                &["-p", "22", "host", "-vi", x],
            ),
            (
                &["host", "-i", absolute, "--", "-i", absolute],
                &["host", "-i", x, "--", "-i", absolute],
            ),
            (
                &["-vi~/.ssh/id_x.pub", "host"],
                &[&args_with_joined, "host"],
            ),
            (&["-4vi", "~/.ssh/id_x", "host"], &["-4vi", x, "host"]),
            (
                &["-i", "/h/.ssh/id_x", "host"],
                &["-i", x_extra, "-i", "/h/.ssh/id_x", "host"],
            ),
            (
                &["-o", "identityfile=~/.ssh/b", "host"],
                &["-i", b_extra, "-o", "identityfile=~/.ssh/b", "host"],
            ),
            (
                &["-oIDENTITYFILE ~/.ssh/b", "host"],
                &["-i", b_extra, "-oIDENTITYFILE ~/.ssh/b", "host"],
            ),
            (
                &[
                    "-p",
                    "22",
                    "-i",
                    "~/.ssh/b",
                    "-v",
                    "-i",
                    absolute,
                    "h",
                    "",
                    "space and 'quotes'\nline",
                    "-i",
                    absolute,
                    "",
                ],
                &[
                    "-p",
                    "22",
                    "-i",
                    b,
                    "-v",
                    "-i",
                    x,
                    "h",
                    "",
                    "space and 'quotes'\nline",
                    "-i",
                    absolute,
                    "",
                ],
            ),
        ] {
            assert_eq!(
                run_script_with(root.path(), &keys, args),
                [&option[..], expected].concat(),
                "{args:?}"
            );
        }
        for args in [
            // The rest doesn't tell this ssh to use the key.
            &["host", "ssh", "-i", absolute, "next"][..],
            &["--", "host", "-i", absolute],
            &["host", "--", "-i", absolute],
            &["-E", "-i", absolute, "host"],
            &["-vE-i~/.ssh/id_x", "host"],
            &["-l", "i", "/h/.ssh/id_x"],
            &["-i", "", "host"],
            &["-i", "/h/.ssh/id_xy", "host"],
            &["-i", "/h/.ssh/a/id_x", "host"],
            &["-o", "IdentityFileX=~/.ssh/b", "host"],
            &["-o", "ProxyCommand=x ~/.ssh/b", "host"],
        ] {
            assert_eq!(
                run_script_with(root.path(), &keys, args),
                [&option[..], args].concat(),
                "{args:?}"
            );
        }
        assert_eq!(
            run_script_with(root.path(), &keys, &["-F", "own", "-i", absolute, "host"]),
            ["-F", "own", "-i", x, "host"]
        );
    }

    #[test]
    fn a_name_in_the_script_is_only_text() {
        let root = scratch();
        for name in ["$(touch planted)", "a'b", "*", "a b;c"] {
            let key =
                KeyCopy::new(root.path(), &named(root.path(), &[name])[0], &PathStyle()).unwrap();
            let copy = key.argument.clone();
            let keys = [key];
            let file = keys[0].original.clone();
            assert_eq!(
                run_script_with(root.path(), &keys, &["-i", &file, "host"])[2..],
                ["-i", &copy, "host"]
            );
            let other = run_script_with(root.path(), &keys, &["-i", "/h/.ssh/other", "host"]);
            assert_eq!(other[2..], ["-i", "/h/.ssh/other", "host"]);
        }
        assert!(!Path::new("planted").exists());
    }

    #[test]
    fn copying_clients_use_their_own_option_shapes() {
        let root = scratch();
        let key =
            KeyCopy::new(root.path(), &named(root.path(), &["id_x"])[0], &PathStyle()).unwrap();
        for (name, args, expected) in [
            (
                "scp",
                &["-DBIN", "-Bi", "~/.ssh/id_x", "local", "h:dest"][..],
                vec!["-DBIN", "-Bi", &key.argument, "local", "h:dest"],
            ),
            (
                "scp",
                &["-p", "local", "h:dest", "-i", "~/.ssh/id_x"],
                vec!["-p", "local", "h:dest", "-i", "~/.ssh/id_x"],
            ),
            (
                "sftp",
                &["-B", "-i", "~/.ssh/id_x", "h"],
                vec!["-B", "-i", "~/.ssh/id_x", "h"],
            ),
            (
                "sftp",
                &["-pi", "~/.ssh/id_x", "h"],
                vec!["-pi", &key.argument, "h"],
            ),
        ] {
            assert_eq!(
                run_script_for(name, root.path(), std::slice::from_ref(&key), args),
                [&["-o", "OPTION=\"a b\""][..], &expected].concat(),
                "{name} {args:?}"
            );
        }
    }

    #[test]
    fn the_copies_of_keys_are_not_shown_and_stand_for_the_key_files() {
        let root = scratch();
        let control = root.path().join("control");
        std::fs::create_dir(&control).unwrap();
        let starter = Starter::write(
            &control,
            root.path(),
            &known_hosts(root.path(), ""),
            &ssh(),
            &[],
            &named(root.path(), &["id_x", "b"]),
        )
        .unwrap();
        let copies = [control.join("keys/id_x.pub"), control.join("keys/b.pub")];
        assert_eq!(
            std::fs::read_to_string(&copies[0]).unwrap(),
            "public id_x\n"
        );
        for copy in &copies {
            assert!(starter.files().any(|file| file == copy));
            assert!(copy.metadata().unwrap().permissions().readonly());
        }
        let [x, b] = [0, 1].map(|n| starter.keys[n].argument.as_str());
        let b_extra = starter.keys[1].prepended.as_str();
        let (program, option) = (starter.ssh.as_str(), starter.option.as_str());
        let argv = |args: &[&str]| args.iter().map(|arg| arg.to_string()).collect::<Vec<_>>();
        let config = "IdentityFile=/h/.ssh/b.pub";
        let joined = format!("-vi{b}");
        let [x_file, b_file] = [0, 1].map(|n| starter.keys[n].original.as_str());
        let joined_file = format!("-vi{b_file}");
        assert_eq!(
            starter.typed_command(argv(&[
                program, "-o", option, "-i", b_extra, "-i", x, &joined, "-o", config, "host"
            ])),
            ["ssh", "-i", x_file, &joined_file, "-o", config, "host"]
        );
        assert_eq!(
            starter.typed_command(argv(&[
                program,
                "host",
                "-vi",
                x,
                "cmd",
                "-i",
                "/remote/key"
            ])),
            ["ssh", "host", "-vi", x_file, "cmd", "-i", "/remote/key"]
        );
        assert_eq!(
            starter.with_key_files(argv(&[
                program, "-i", b_extra, "-x", "-i", x, "host", &joined, "--", "-i", x
            ])),
            [
                program,
                "-o",
                &starter.keys[1].real,
                "-x",
                "-o",
                &starter.keys[0].real,
                "host",
                "-vo",
                &starter.keys[1].real,
                "--",
                "-i",
                x
            ]
        );
        starter.remove();
        assert_eq!(std::fs::read_dir(&control).unwrap().count(), 0);
    }

    #[test]
    fn openssh_does_not_warn_about_the_replaced_missing_key() {
        let root = scratch();
        let root = root.path();
        let control = root.join("control");
        std::fs::create_dir(&control).unwrap();
        let mut keys = named(root, &["id_x"]);
        let (_, public) = test_key(3);
        keys[0].public = format!(
            "ssh-ed25519 {}\n",
            base64::engine::general_purpose::STANDARD.encode(public)
        );
        let starter =
            Starter::write(&control, root, &known_hosts(root, ""), &ssh(), &[], &keys).unwrap();
        let missing = keys[0].file.to_str().unwrap();
        assert!(!keys[0].file.exists());

        let run = |program: &Path, args: &[&str]| {
            let output = Command::new(program).args(args).output().unwrap();
            let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
            assert!(output.status.success(), "{stderr}");
            (String::from_utf8(output.stdout).unwrap(), stderr)
        };
        let args = ["-F", "/dev/null", "-G", "server.test", "-i", missing, "cmd"];
        let warning = format!("Warning: Identity file {missing} not accessible");
        assert!(run(Path::new("/usr/bin/ssh"), &args).1.contains(&warning));
        let (config, stderr) = run(&platform::executable(&starter.folder, "ssh"), &args);
        assert!(!stderr.contains("Warning: Identity file"), "{stderr}");
        let copy = &starter.keys[0].argument;
        assert!(
            config
                .lines()
                .any(|line| line == format!("identityfile {copy}")),
            "{config}"
        );

        let probe = starter.with_key_files(
            [
                starter.ssh.as_str(),
                "-F",
                "/dev/null",
                "-G",
                "server.test",
                "-i",
                copy,
                "cmd",
            ]
            .map(str::to_owned)
            .to_vec(),
        );
        let (config, stderr) = run(
            Path::new("/usr/bin/ssh"),
            &probe[1..].iter().map(String::as_str).collect::<Vec<_>>(),
        );
        assert!(!stderr.contains("Warning: Identity file"), "{stderr}");
        assert!(
            config
                .lines()
                .any(|line| line == format!("identityfile {missing}")),
            "{config}"
        );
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
        std::fs::create_dir(task.paths.control_dir.join(KEYS)).unwrap();
        std::fs::write(task.paths.control_dir.join("keys/id_x.pub"), "left").unwrap();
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
        let starter = Starter::write(&control, root, &known, &ssh(), &[], &[]).unwrap();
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
