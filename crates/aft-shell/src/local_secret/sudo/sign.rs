//! Evidence for forwarding command input, not for releasing a password.

use super::SUDO_COMMAND_PATH;
use std::collections::HashSet;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

const NAME_BYTES: usize = if cfg!(target_os = "macos") { 16 } else { 15 };

// These programs can also appear as a PAM helper's interpreter. Even when
// requested directly, their names only count with a verified PAM stack.
const INTERPRETERS: &[&str] = &[
    "ash",
    "awk",
    "bash",
    "busybox",
    "csh",
    "dash",
    "deno",
    "elvish",
    "fish",
    "gawk",
    "guile",
    "java",
    "julia",
    "ksh",
    "lua",
    "luajit",
    "mawk",
    "mksh",
    "node",
    "nodejs",
    "nu",
    "osascript",
    "perl",
    "php",
    "pwsh",
    "pypy",
    "python",
    "Rscript",
    "ruby",
    "sh",
    "tclsh",
    "tcsh",
    "wish",
    "zsh",
];

pub(super) struct CommandNames(HashSet<Vec<u8>>);

impl CommandNames {
    pub(super) fn for_command(command: &str, cwd: &Path, session: &str) -> Self {
        let system = Path::new("/etc/pam.d");
        #[cfg(any(test, feature = "test-support"))]
        let fixture = crate::local_secret::sudo_approval::test_support::executable(session)
            .map(|path| path.with_file_name("pam.d"));
        #[cfg(any(test, feature = "test-support"))]
        let system = fixture.as_deref().unwrap_or(system);
        let _ = session;
        Self::collect(command, cwd, &Pam::load(system, cfg!(target_os = "macos")))
    }

    fn collect(command: &str, cwd: &Path, pam: &Pam) -> Self {
        let path = resolve(command, cwd);
        let resolved = path.as_ref().and_then(|path| fs::canonicalize(path).ok());
        let interpreter = resolved.as_deref().and_then(shebang);
        let mut names = HashSet::new();
        let mut add = |name: &str, shared: bool| {
            let bytes = name.as_bytes();
            let short = &bytes[..bytes.len().min(NAME_BYTES)];
            if name != "sudo"
                && (pam.safe || !shared)
                && !pam.helpers.contains(bytes)
                && !pam.helpers.contains(short)
            {
                names.insert(bytes.to_vec());
                names.insert(short.to_vec());
                if let Some(running) = pam.macos.then(|| macos_running_name(name)).flatten() {
                    names.insert(running.into_bytes());
                }
            }
        };
        for name in [basename(command), resolved.as_deref().and_then(file_name)]
            .into_iter()
            .flatten()
        {
            add(
                name,
                shared_name(name) || interpreter.as_deref() == Some(name),
            );
        }
        if let Some(interpreter) = interpreter {
            add(&interpreter, true);
        }
        Self(names)
    }
}

fn basename(word: &str) -> Option<&str> {
    file_name(Path::new(word))
}

fn file_name(path: &Path) -> Option<&str> {
    path.file_name()?.to_str()
}

fn shared_name(name: &str) -> bool {
    INTERPRETERS.iter().any(|stem| {
        name.strip_prefix(stem).is_some_and(|suffix| {
            suffix.is_empty()
                || suffix.as_bytes()[0].is_ascii_digit()
                    && suffix
                        .bytes()
                        .all(|byte| byte.is_ascii_digit() || byte == b'.')
        })
    })
}

/// The name of the process when a macOS program hands over to another one:
/// `/bin/sh` runs the shell that a system link selects, and the `python3` of
/// Apple and python.org runs `Python` from its framework.
fn macos_running_name(name: &str) -> Option<String> {
    if name == "sh" {
        let selected = fs::read_link("/private/var/select/sh").ok();
        let shell = selected.as_deref().and_then(file_name).unwrap_or("bash");
        return Some(shell.to_owned());
    }
    (name.starts_with("python") && shared_name(name)).then(|| "Python".to_owned())
}

fn resolve(command: &str, cwd: &Path) -> Option<PathBuf> {
    use std::os::unix::fs::PermissionsExt;
    if command.contains('/') {
        return Some(cwd.join(command));
    }
    SUDO_COMMAND_PATH
        .split(':')
        .map(|dir| Path::new(dir).join(command))
        .find(|path| {
            path.metadata()
                .is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
        })
}

fn open_regular(path: &Path) -> io::Result<File> {
    // Neither a command path nor a malformed PAM include may stall a start
    // by naming a FIFO instead of a regular file.
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(path)?;
    if !file.metadata()?.is_file() {
        return Err(io::ErrorKind::InvalidData.into());
    }
    Ok(file)
}

fn shebang(path: &Path) -> Option<String> {
    let mut bytes = Vec::new();
    open_regular(path)
        .ok()?
        .take(4096)
        .read_to_end(&mut bytes)
        .ok()?;
    let rest = bytes.strip_prefix(b"#!")?;
    let line = rest.split(|&byte| byte == b'\n').next()?;
    let mut words = std::str::from_utf8(line).ok()?.split_ascii_whitespace();
    let program = basename(words.next()?)?;
    if program != "env" {
        return Some(program.to_owned());
    }
    // env -S can separate an interpreter name and options in the shebang.
    let word = words.next()?;
    basename(if word == "-S" { words.next()? } else { word }).map(str::to_owned)
}

#[derive(Default)]
struct Pam {
    safe: bool,
    helpers: HashSet<Vec<u8>>,
    macos: bool,
}

impl Pam {
    fn load(root: &Path, macos: bool) -> Self {
        let mut result = Self {
            safe: true,
            macos,
            ..Self::default()
        };
        let mut seen = HashSet::new();
        result.scan(root, &root.join("sudo"), false, &mut seen);
        result.scan(root, &root.join("sudo_local"), true, &mut seen);
        result
    }

    fn scan(&mut self, root: &Path, path: &Path, optional: bool, seen: &mut HashSet<PathBuf>) {
        let file = match open_regular(path) {
            Ok(file) => file,
            Err(error) if optional && error.kind() == io::ErrorKind::NotFound => return,
            Err(_) => {
                self.safe = false;
                return;
            }
        };
        const LIMIT: u64 = 128 * 1024;
        if seen.len() >= 128 {
            self.safe = false;
            return;
        }
        let is_sudo = path == root.join("sudo");
        let Ok(path) = path.canonicalize() else {
            self.safe = false;
            return;
        };
        if !seen.insert(path) {
            return;
        }
        let mut text = String::new();
        if !file
            .take(LIMIT + 1)
            .read_to_string(&mut text)
            .is_ok_and(|n| n <= LIMIT as usize)
        {
            self.safe = false;
            return;
        }
        let text = text.replace("\\\n", " ");
        for line in text.lines() {
            let words: Vec<_> = line
                .split('#')
                .next()
                .unwrap_or_default()
                .split_ascii_whitespace()
                .collect();
            let include = match words.as_slice() {
                ["@include", rest @ ..] | [_, "include" | "substack", rest @ ..] => Some(rest),
                _ => None,
            };
            if let Some(include) = include {
                if let [path] = include {
                    let target = root.join(path);
                    // macOS ships an include for the optional local override
                    // even on machines that have never created that file.
                    let optional_local = self.macos && is_sudo && target == root.join("sudo_local");
                    self.scan(root, &target, optional_local, seen);
                } else {
                    self.safe = false;
                }
                continue;
            }
            // Look past either a simple control word or a bracketed control
            // expression. Ignore arguments on modules other than these two.
            let mut fields = words.iter().skip(1);
            if fields
                .next()
                .is_some_and(|control| control.starts_with('[') && !control.ends_with(']'))
            {
                for field in fields.by_ref() {
                    if field.ends_with(']') {
                        break;
                    }
                }
            }
            let module = fields.next().and_then(|module| basename(module));
            if matches!(
                module,
                Some("pam_exec" | "pam_exec.so" | "pam_script" | "pam_script.so")
            ) {
                self.safe = false;
                for word in fields {
                    let program = word.trim_matches(['\'', '"']);
                    self.exclude(program);
                    if let Ok(real) = Path::new(program).canonicalize() {
                        if let Some(name) = file_name(&real) {
                            self.exclude(name);
                        }
                    }
                }
            }
        }
    }

    fn exclude(&mut self, program: &str) {
        if let Some(name) = basename(program) {
            let bytes = name.as_bytes();
            self.helpers.insert(bytes.to_vec());
            self.helpers
                .insert(bytes[..bytes.len().min(NAME_BYTES)].to_vec());
        }
    }
}

pub(super) struct Sign {
    pid: u32,
    start: Option<u64>,
    names: CommandNames,
    last: Option<Instant>,
    seen: bool,
}

impl Sign {
    pub(super) fn new(pid: u32, names: CommandNames) -> Self {
        Self {
            pid,
            start: process(pid).map(|p| p.start),
            names,
            last: None,
            seen: false,
        }
    }

    pub(super) fn check(&mut self) -> bool {
        if self.seen
            || self.names.0.is_empty()
            || self.start.is_none()
            || self
                .last
                .is_some_and(|last| last.elapsed() < Duration::from_millis(10))
        {
            return self.seen;
        }
        self.last = Some(Instant::now());
        let Some(root) = process(self.pid).filter(|p| Some(p.start) == self.start) else {
            return false;
        };
        let mut pending = vec![(self.pid, root.clone())];
        let mut visited = HashSet::new();
        let mut tree = Children::new();
        while let Some((pid, previous)) = pending.pop() {
            if !visited.insert(pid) {
                continue;
            }
            let Some(current) =
                process(pid).filter(|p| p.start == previous.start && p.parent == previous.parent)
            else {
                continue;
            };
            if current
                .name
                .as_ref()
                .is_some_and(|name| self.names.0.contains(name))
                && process(self.pid).is_some_and(|p| p.start == root.start)
            {
                self.seen = true;
                break;
            }
            for child in tree.of(pid) {
                // Confirm a sampled child still belongs to this incarnation of
                // its parent before walking into it.
                if let Some(process) =
                    process(child).filter(|p| p.parent == pid && p.start >= current.start)
                {
                    pending.push((child, process));
                }
            }
        }
        self.seen
    }
}

#[derive(Clone)]
struct Process {
    start: u64,
    parent: u32,
    name: Option<Vec<u8>>,
}

#[cfg(target_os = "linux")]
fn process(pid: u32) -> Option<Process> {
    let stat = fs::read(format!("/proc/{pid}/stat")).ok()?;
    let begin = stat.iter().position(|byte| *byte == b'(')? + 1;
    let end = stat.windows(2).rposition(|pair| pair == b") ")?;
    let mut fields = std::str::from_utf8(stat.get(end + 2..)?)
        .ok()?
        .split_ascii_whitespace();
    Some(Process {
        parent: fields.nth(1)?.parse().ok()?,
        start: fields.nth(17)?.parse().ok()?,
        name: Some(stat.get(begin..end)?.to_vec()),
    })
}

#[cfg(target_os = "macos")]
fn process(pid: u32) -> Option<Process> {
    let p = aft_base::fs_lock::macos_kinfo(pid)?;
    Some(Process {
        start: p.started_at_us?,
        parent: p.ppid,
        name: (!p.comm.contains('\u{fffd}')).then(|| p.comm.into_bytes()),
    })
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn process(_: u32) -> Option<Process> {
    None
}

struct Children {
    #[cfg(target_os = "macos")]
    by_parent: std::collections::HashMap<u32, Vec<u32>>,
}

impl Children {
    fn new() -> Self {
        Self {
            #[cfg(target_os = "macos")]
            by_parent: libproc::processes::pids_by_type(libproc::processes::ProcFilter::All)
                .unwrap_or_default()
                .into_iter()
                .filter_map(|pid| Some((pid, super::short_info(i32::try_from(pid).ok()?)?.parent)))
                .fold(
                    std::collections::HashMap::<_, Vec<_>>::new(),
                    |mut map, (pid, parent)| {
                        map.entry(parent).or_default().push(pid);
                        map
                    },
                ),
        }
    }

    fn of(&mut self, pid: u32) -> Vec<u32> {
        #[cfg(target_os = "linux")]
        {
            let Ok(entries) = fs::read_dir(format!("/proc/{pid}/task")) else {
                return Vec::new();
            };
            entries
                .flatten()
                .filter_map(|entry| fs::read_to_string(entry.path().join("children")).ok())
                .flat_map(|children| {
                    children
                        .split_ascii_whitespace()
                        .filter_map(|word| word.parse().ok())
                        .collect::<Vec<_>>()
                })
                .collect()
        }
        #[cfg(target_os = "macos")]
        {
            self.by_parent.remove(&pid).unwrap_or_default()
        }
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        {
            let _ = pid;
            Vec::new()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sudo_sign_excludes_pam_helpers_and_their_interpreter() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        fs::write(
            root.join("sudo"),
            "@include common-auth\nauth optional pam_permit.so\n",
        )
        .unwrap();
        fs::write(root.join("common-auth"), "auth substack another\n").unwrap();
        fs::write(
            root.join("another"),
            "auth [success=1 default=ignore] /lib/pam_exec.so quiet /some/long-pam-helper-name\n",
        )
        .unwrap();
        let script = root.join("read-a-line");
        fs::write(&script, "#!/usr/bin/env -S python3 -u\n").unwrap();
        let alias = root.join("alias");
        std::os::unix::fs::symlink(&script, &alias).unwrap();

        let pam = Pam::load(root, false);
        let names = CommandNames::collect("./alias", root, &pam).0;
        assert!(names.contains(b"alias".as_slice()));
        assert!(names.contains(b"read-a-line".as_slice()));
        assert!(!names.contains(b"python3".as_slice()));
        assert!(
            CommandNames::collect("/some/long-pam-helper-name", root, &pam)
                .0
                .is_empty()
        );
        assert!(CommandNames::collect("/bin/bash", root, &pam).0.is_empty());
        assert!(CommandNames::collect("/usr/bin/tee", root, &pam)
            .0
            .contains(b"tee".as_slice()));

        fs::write(root.join("another"), "auth optional pam_permit.so\n").unwrap();
        assert!(
            CommandNames::collect("./alias", root, &Pam::load(root, false))
                .0
                .contains(b"python3".as_slice())
        );
        fs::write(root.join("sudo_local"), "auth include missing\n").unwrap();
        assert!(
            !CommandNames::collect("./alias", root, &Pam::load(root, false))
                .0
                .contains(b"python3".as_slice())
        );
    }

    #[test]
    fn sudo_sign_knows_the_names_under_which_macos_runs_sh_and_python() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        fs::write(root.join("sudo"), "auth required pam_permit.so\n").unwrap();
        fs::write(root.join("report"), "#!/usr/bin/env python3\n").unwrap();
        let shell = fs::read_link("/private/var/select/sh")
            .ok()
            .and_then(|path| file_name(&path).map(str::to_owned))
            .unwrap_or_else(|| "bash".to_owned());
        for (command, running) in [
            ("/bin/sh", shell.as_str()),
            ("python3", "Python"),
            ("python3.13", "Python"),
            ("./report", "Python"),
        ] {
            let names = |macos| CommandNames::collect(command, root, &Pam::load(root, macos)).0;
            assert!(names(true).contains(running.as_bytes()), "{command}");
        }
        let elsewhere = CommandNames::collect("./report", root, &Pam::load(root, false)).0;
        assert!(!elsewhere.contains(b"Python".as_slice()));

        fs::write(root.join("sudo"), "auth required pam_exec.so /bin/check\n").unwrap();
        let unsure = CommandNames::collect("/bin/sh", root, &Pam::load(root, true)).0;
        assert!(unsure.is_empty(), "a PAM helper can run in the same shell");
    }

    #[test]
    fn sudo_sign_sees_a_running_sh_script_by_its_real_process_name() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        fs::write(root.join("sudo"), "auth required pam_permit.so\n").unwrap();
        let script = root.join("read-a-line");
        fs::write(&script, "#!/bin/sh\n: > ready\nread -r line\n").unwrap();
        fs::set_permissions(&script, fs::Permissions::from_mode(0o700)).unwrap();
        let pam = Pam::load(root, cfg!(target_os = "macos"));
        for (program, arguments) in [
            (script.as_path(), &[][..]),
            (Path::new("/bin/sh"), &["-c", ": > ready; read -r line"][..]),
        ] {
            let _ = fs::remove_file(root.join("ready"));
            let mut child = std::process::Command::new(program)
                .args(arguments)
                .current_dir(root)
                .stdin(std::process::Stdio::piped())
                .spawn()
                .unwrap();
            let deadline = Instant::now() + Duration::from_secs(20);
            while !root.join("ready").exists() && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(5));
            }
            let names = CommandNames::collect(program.to_str().unwrap(), root, &pam);
            let seen = Sign::new(child.id(), names).check();
            let name = process(child.id()).and_then(|process| process.name);
            drop(child.stdin.take());
            child.wait().unwrap();
            assert!(seen, "{} runs as {name:?}", program.display());
        }
    }

    #[test]
    fn sudo_sign_allows_only_the_missing_macos_local_override() {
        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().join("private");
        let root = dir.path().join("etc");
        fs::create_dir(&real).unwrap();
        std::os::unix::fs::symlink(&real, &root).unwrap();
        let fixture = include_str!("../../../tests/fixtures/sudo-pam-macos");
        fs::write(root.join("sudo"), fixture).unwrap();
        assert!(Pam::load(&root, true).safe);
        assert!(!Pam::load(&root, false).safe);

        fs::write(root.join("sudo_local"), "auth include another\n").unwrap();
        assert!(!Pam::load(&root, true).safe);
        fs::remove_file(root.join("sudo_local")).unwrap();
        fs::write(root.join("sudo"), "auth include another\n").unwrap();
        fs::write(root.join("another"), "auth include sudo_local\n").unwrap();
        assert!(!Pam::load(&root, true).safe);
    }
}
