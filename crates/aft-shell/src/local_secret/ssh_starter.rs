//! Lets ssh in a sandbox that closes `~/.ssh` find the servers the person knows.
//!
//! The call gets a scrambled copy of the known servers, and a folder at the front of
//! its `PATH` with an `ssh` that points the real ssh to the copy. Git and rsync start
//! ssh through `PATH`, so they use it too.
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
use std::ffi::{OsStr, OsString};
use std::io;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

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
struct KeyCopy {
    /// The file name in `~/.ssh`.
    name: String,
    copy: PathBuf,
    /// `copy`, as the starter passes it after `-i`.
    argument: String,
    /// The text after `-o` that names the key file itself.
    real: String,
}

impl KeyCopy {
    /// `None` if ssh can't read one of the paths back. ssh looks for the file after `-i`
    /// before it expands `%`, so a path with `%` has no spelling that works there.
    fn new(control: &Path, key: &NamedKey) -> Option<Self> {
        let copy = control.join(KEYS).join(format!("{}.pub", key.name));
        path_option("IdentityFile", &copy)?;
        let argument = copy.to_str().filter(|path| !path.contains('%'))?.to_owned();
        Some(Self {
            name: key.name.clone(),
            argument,
            real: path_option("IdentityFile", &key.file)?,
            copy,
        })
    }

    fn is_named_in(&self, argument: &str) -> bool {
        argument
            .strip_suffix(".pub")
            .unwrap_or(argument)
            .strip_suffix(self.name.as_str())
            .is_some_and(|folder| folder.ends_with(".ssh/"))
    }
}

impl Starter {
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
    ) -> Option<Self> {
        let control = control.canonicalize().ok()?;
        let folder = control.join(PROGRAMS);
        std::env::join_paths([&folder]).ok()?;
        let copy = control.join("known_hosts");
        let programs = std::iter::once(("ssh", ssh))
            .chain(copying.iter().map(|(name, binary)| (*name, binary)))
            .map(|(name, binary)| Some((folder.join(name), binary.path().to_str()?)))
            .collect::<Option<Vec<_>>>()?;
        let keys = keys
            .iter()
            .filter_map(|key| Some((KeyCopy::new(&control, key)?, key.public.as_str())))
            .collect::<Vec<_>>();
        let (keys, public_keys): (Vec<_>, Vec<_>) = keys.into_iter().unzip();
        let starter = Self {
            option: path_option("UserKnownHostsFile", &copy)?,
            keys,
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
            if !starter.keys.is_empty() {
                crate::private_storage::create_dir(&control.join(KEYS))?;
            }
            for (key, public) in starter.keys.iter().zip(&public_keys) {
                crate::private_storage::write(&key.copy, public)?;
                set_mode(&key.copy, 0o400)?;
            }
            crate::private_storage::create_dir(&starter.folder)?;
            for (path, program) in &programs {
                let script = script(program, &starter.option, starts, &starter.keys);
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
            .chain(self.keys.iter().map(|key| &key.copy))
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
        let Some((_, mut typed)) = argv.split_first().filter(|(ssh, _)| **ssh == self.ssh) else {
            return argv;
        };
        if let [flag, option, rest @ ..] = typed {
            if flag == "-o" && *option == self.option {
                typed = rest;
            }
        }
        let mut added = Vec::new();
        for key in &self.keys {
            if let [flag, copy, rest @ ..] = typed {
                if flag == "-i" && *copy == key.argument {
                    typed = rest;
                    added.push(key);
                }
            }
        }
        // The starter adds a copy only for a key that the call names itself. Hiding
        // another one would hide which key the login uses.
        let named = |key: &KeyCopy| typed.iter().any(|argument| key.is_named_in(argument));
        let additions = argv.len() - 1 - typed.len();
        if additions > 0 && added.into_iter().all(named) {
            argv.splice(..=additions, ["ssh".to_owned()]);
        }
        argv
    }

    /// The same command line with the key files themselves instead of their copies, so
    /// that `ssh -G` names the files that AFT can unlock. In the sandbox, ssh drops a
    /// closed file after `-i`, but not one in this option.
    pub(crate) fn with_key_files(&self, mut argv: Vec<String>) -> Vec<String> {
        for at in 1..argv.len() {
            let key = self.keys.iter().find(|key| key.argument == argv[at]);
            if let Some(key) = key.filter(|_| argv[at - 1] == "-i") {
                argv[at - 1] = "-o".into();
                argv[at] = key.real.clone();
            }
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
        if let Some(keys) = self.keys.first().and_then(|key| key.copy.parent()) {
            let _ = std::fs::remove_dir(keys);
        }
    }
}

fn set_mode(path: &Path, mode: u32) -> io::Result<()> {
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))
}

/// The option that names a file, or `None` if ssh can't read this path back.
///
/// ssh splits the value into words, then expands `%` and `${`. It has no escape for
/// `${`.
fn path_option(option: &str, path: &Path) -> Option<String> {
    let path = path.to_str()?;
    if path.contains("${") || path.contains(char::is_control) {
        return None;
    }
    let path = path
        .replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace('%', "%%");
    Some(format!("{option}=\"{path}\""))
}

/// ssh's options without and with a value. scp and sftp use some of them differently,
/// which can only make the starter overlook a key.
const FLAGS: &str = "46AaCfGgKkMNnqsTtVvXxYy";
const WITH_VALUE: &str = "BbcDEeFIiJLlmOoPpQRSWw";

/// A call that names its own list or configuration file keeps it, because the option
/// with the copy would win over that configuration file. The patterns may match too
/// much: then the program doesn't get the copy of the known servers.
///
/// For a jump host, ssh starts a second ssh without the copy, so a failure there says
/// nothing about the person's list. Such a start isn't counted in `starts`.
///
/// An `-i` doesn't replace the `IdentityFile` lines of a configuration file, so every
/// call gets the copies of its `keys`.
///
/// `exec` keeps the process id and makes the process the real program, which is what
/// AFT's agent checks.
fn script(program: &str, option: &str, starts: &str, keys: &[KeyCopy]) -> String {
    let any_case = |name: &str| {
        name.chars()
            .map(|c| format!("[{}{}]", c.to_ascii_uppercase(), c.to_ascii_lowercase()))
            .collect::<String>()
    };
    let mut script = format!(
        "#!/bin/sh\n\
         _aft_own=\n\
         _aft_jump=\n\
         {init}\
         for _aft_argument do\n\
         case $_aft_argument in\n\
         -F*|-[!o-]*F*|*{own_list}*) _aft_own=1 ;;\n\
         -J*|-[!o-]*J*|*{jump}*) _aft_jump=1 ;;\n\
         esac\n",
        init = if keys.is_empty() {
            String::new()
        } else {
            let keys = (0..keys.len()).map(|n| format!("_aft_key{n}=\n"));
            keys.collect::<String>() + "_aft_option=\n_aft_operands=\n"
        },
        own_list = any_case("UserKnownHostsFile"),
        jump = any_case("ProxyJump"),
    );
    if !keys.is_empty() {
        // Join an option with its value. After the server's name comes the remote
        // command, whose options are not ssh's.
        script.push_str(&format!(
            "case $_aft_option in\n\
             -[{WITH_VALUE}]|-[{FLAGS}]*[{WITH_VALUE}])\n\
             _aft_word=$_aft_option$_aft_argument\n\
             _aft_option= ;;\n\
             *)\n\
             _aft_word=$_aft_argument\n\
             _aft_option=$_aft_argument\n\
             case $_aft_argument in\n\
             -*) ;;\n\
             *) _aft_operands=.$_aft_operands ;;\n\
             esac ;;\n\
             esac\n\
             case $_aft_operands in ..*) continue ;; esac\n"
        ));
    }
    let identity = any_case("IdentityFile");
    for (number, key) in keys.iter().enumerate() {
        let private = quote(&format!(".ssh/{}", key.name));
        let public = quote(&format!(".ssh/{}.pub", key.name));
        let patterns = [private, public]
            .iter()
            .flat_map(|file| {
                [
                    format!("-i*{file}"),
                    format!("-[{FLAGS}]*i*{file}"),
                    format!("-o{identity}[!A-Za-z]*{file}"),
                ]
            })
            .collect::<Vec<_>>()
            .join("|");
        script.push_str(&format!(
            "case $_aft_word in {patterns}) _aft_key{number}=1 ;; esac\n"
        ));
    }
    script.push_str("done\n");
    // The last one added is the first argument.
    for (number, key) in keys.iter().enumerate().rev() {
        script.push_str(&format!(
            "[ \"$_aft_key{number}\" ] && set -- -i {} \"$@\"\n",
            quote(&key.argument)
        ));
    }
    script.push_str(&format!(
        "[ \"$_aft_own\" ] && exec {program} \"$@\"\n\
         [ \"$_aft_jump\" ] || printf . 2>/dev/null >>{starts}\n\
         exec {program} -o {option} \"$@\"\n",
        program = quote(program),
        starts = quote(starts),
        option = quote(option),
    ));
    script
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
        Starter::write(control, root, &known_hosts, &ssh(), &[("scp", ssh())], &[])
    }

    /// Runs the starter script for a program that prints its name and arguments. The
    /// script counts its starts in the file `starts` below `root`.
    fn run_script(root: &Path, args: &[&str]) -> Vec<String> {
        run_script_with(root, &[], args)
    }

    fn run_script_with(root: &Path, keys: &[KeyCopy], args: &[&str]) -> Vec<String> {
        let program = root.join("real program's");
        std::fs::write(&program, "#!/bin/sh\nprintf '%s\\n' \"$$\" \"$@\"\n").unwrap();
        set_mode(&program, 0o700).unwrap();
        let path = root.join("starter");
        let starts = root.join("starts of 'this' call");
        let script = script(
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
    fn the_starter_adds_the_copy_of_each_key_that_ssh_is_told_to_use() {
        let root = scratch();
        let keys = named(root.path(), &["id_x", "b"])
            .iter()
            .map(|key| KeyCopy::new(root.path(), key).unwrap())
            .collect::<Vec<_>>();
        let [x, b] = [0, 1].map(|n| keys[n].argument.as_str());
        let option = ["-o", "OPTION=\"a b\""];
        for (args, copies) in [
            (&["-i", "/h/.ssh/id_x", "host"][..], &["-i", x][..]),
            (&["-i~/.ssh/id_x.pub", "host"], &["-i", x]),
            (&["-4vi", "/h/.ssh/id_x", "host"], &["-i", x]),
            (&["host", "-i", "/h/.ssh/id_x"], &["-i", x]),
            (&["-o", "identityfile=~/.ssh/b", "host"], &["-i", b]),
            (&["-oIDENTITYFILE ~/.ssh/b", "host"], &["-i", b]),
            (
                &[
                    "-p",
                    "22",
                    "-i",
                    "/h/.ssh/b",
                    "-v",
                    "-i",
                    "/h/.ssh/id_x",
                    "h",
                ],
                &["-i", x, "-i", b],
            ),
            // The rest doesn't tell this ssh to use the key.
            (&["host", "ssh", "-i", "/h/.ssh/id_x", "next"], &[]),
            (&["-p22", "host", "ssh", "-i", "/h/.ssh/id_x"], &[]),
            (&["-v", "host", "ssh", "-i", "/h/.ssh/id_x"], &[]),
            (&["-l", "i", "/h/.ssh/id_x"], &[]),
            (&["-i", "/h/.ssh/id_xy", "host"], &[]),
            (&["-i", "/h/.ssh/a/id_x", "host"], &[]),
            (&["-o", "IdentityFileX=~/.ssh/b", "host"], &[]),
            (&["-o", "ProxyCommand=x ~/.ssh/b", "host"], &[]),
            (&["/h/.ssh/id_x", "host"], &[]),
        ] {
            let expected = [&option[..], copies, args].concat();
            assert_eq!(run_script_with(root.path(), &keys, args), expected);
            // The call's own configuration file stays the only one that ssh reads.
            let own = [&["-F", "own"], args].concat();
            let expected = [copies, &own].concat();
            assert_eq!(run_script_with(root.path(), &keys, &own), expected);
        }
    }

    #[test]
    fn a_name_in_the_script_is_only_text() {
        let root = scratch();
        for name in ["$(touch planted)", "a'b", "*", "a b;c"] {
            let key = KeyCopy::new(root.path(), &named(root.path(), &[name])[0]).unwrap();
            let copy = key.argument.clone();
            let keys = [key];
            let file = format!("/h/.ssh/{name}");
            assert_eq!(
                run_script_with(root.path(), &keys, &["-i", &file, "host"])[2..],
                ["-i", &copy, "-i", &file, "host"]
            );
            let other = run_script_with(root.path(), &keys, &["-i", "/h/.ssh/other", "host"]);
            assert_eq!(other[2..], ["-i", "/h/.ssh/other", "host"]);
        }
        assert!(!Path::new("planted").exists());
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
        let [x, b] = [&copies[0], &copies[1]].map(|copy| copy.to_str().unwrap());
        let (program, option) = (starter.ssh.as_str(), starter.option.as_str());
        let argv = |args: &[&str]| args.iter().map(|arg| arg.to_string()).collect::<Vec<_>>();
        let typed = [
            "-i",
            "~/.ssh/id_x",
            "-o",
            "IdentityFile=/h/.ssh/b.pub",
            "host",
        ];
        for added in [
            &["-o", option, "-i", x, "-i", b][..],
            &["-o", option, "-i", b],
            &["-i", x],
        ] {
            let shown = starter.typed_command(argv(&[&[program], added, &typed].concat()));
            assert_eq!(shown, [&["ssh"], &typed[..]].concat(), "{added:?}");
        }
        for shown in [
            // The call doesn't name this key, so the starter didn't add it.
            argv(&[program, "-o", option, "-i", x, "host"]),
            argv(&[program, "-i", x, "-i", "~/.ssh/b", "host"]),
            argv(&["/other/ssh", "-i", x, "-i", "~/.ssh/id_x", "host"]),
        ] {
            assert_eq!(starter.typed_command(shown.clone()), shown);
        }
        // Only the starter's own additions disappear.
        assert_eq!(
            starter.typed_command(argv(&[program, "-i", x, "-i", x, "-i", "~/.ssh/id_x"])),
            ["ssh", "-i", x, "-i", "~/.ssh/id_x"]
        );
        let file = format!(
            "IdentityFile=\"{}\"",
            root.path().join(".ssh/id_x").display()
        );
        assert_eq!(
            starter.with_key_files(argv(&[program, "-x", "-i", x, "host", "-i"])),
            [program, "-x", "-o", &file, "host", "-i"]
        );
        starter.remove();
        assert_eq!(std::fs::read_dir(&control).unwrap().count(), 0);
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
