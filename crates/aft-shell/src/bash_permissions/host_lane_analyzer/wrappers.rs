use std::path::Path;

use super::syntax::{argument, assignment_name, Word};
use super::NotProvable as Refusal;

mod find;

#[derive(Clone, Copy)]
pub(super) struct Invocation<'a> {
    pub program: &'a str,
    pub args: &'a [Word],
    pub find_action: Option<FindAction>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum FindAction {
    CallerDirectory,
    MatchDirectory,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Wrapper {
    Env,
    Timeout,
    Nice,
    Nohup,
    Stdbuf,
    Setsid,
    Time,
    Arch,
    Caffeinate,
    Flock,
    Find,
    Open,
}

pub(super) fn children<'a>(
    invocation: Invocation<'a>,
    canonical: &Path,
) -> Result<Vec<Invocation<'a>>, Refusal> {
    let Invocation {
        program,
        args,
        find_action,
    } = invocation;
    let typed = basename(Path::new(program))?;
    let real = basename(canonical)?;
    // Name rules ignore letter case: a case-insensitive volume finds the same
    // file under any spelling the agent types.
    let (typed_name, real_name) = (typed.to_ascii_lowercase(), real.to_ascii_lowercase());
    let (typed_name, real_name) = (gnu_name(&typed_name), gnu_name(&real_name));
    for name in [typed_name, real_name] {
        if dispatcher(name, args, find_action)? {
            return Err(Refusal::Dispatcher);
        }
    }
    let children = unwrap(invocation, typed_name, real_name)?;
    // A grant names the canonical file only. A program started under another
    // name can behave differently: a multi-call binary such as BusyBox picks
    // its applet from that name. Requiring the file's own name means every
    // match runs under the same name the person approved.
    if typed != real {
        return Err(Refusal::RenamedProgram);
    }
    Ok(children)
}

/// Visit each child the saved-program argument scan must check. The program
/// proof already requires the typed and canonical basenames to match, so the
/// scanner can use the typed path without resolving or opening an executable.
pub(in crate::bash_permissions) fn scan_children(
    program: &str,
    raw_args: &[String],
    mut visit: impl FnMut(&str, &[Option<String>], bool),
) -> Result<(), Refusal> {
    let lower = basename(Path::new(program))?.to_ascii_lowercase();
    let name = gnu_name(&lower);
    if Wrapper::named(name).is_none() {
        return Ok(());
    }
    let args = raw_args
        .iter()
        .map(|raw| argument(raw))
        .collect::<Result<Vec<_>, _>>()?;
    let initial = Invocation {
        program,
        args: &args,
        find_action: None,
    };
    let mut pending = unwrap(initial, name, name)?;
    while let Some(child) = pending.pop() {
        let lower = basename(Path::new(child.program))?.to_ascii_lowercase();
        let name = gnu_name(&lower);
        let words: Vec<_> = child
            .args
            .iter()
            .map(|arg| {
                // find replaces its placeholder at runtime, even in a
                // quoted argument. It does not preserve the scanned word.
                (!arg.glob && !(child.find_action.is_some() && arg.text.contains("{}")))
                    .then(|| arg.text.clone())
            })
            .collect();
        visit(
            name,
            &words,
            child.find_action != Some(FindAction::MatchDirectory),
        );
        pending.extend(unwrap(child, name, name)?);
    }
    Ok(())
}

fn unwrap<'a>(
    invocation: Invocation<'a>,
    typed: &str,
    real: &str,
) -> Result<Vec<Invocation<'a>>, Refusal> {
    let Invocation {
        program,
        args,
        find_action,
    } = invocation;
    let wrapper = match (Wrapper::named(typed), Wrapper::named(real)) {
        (Some(a), Some(b)) if a != b => return Err(Refusal::ConflictingWrappers),
        (Some(wrapper), _) | (_, Some(wrapper)) => wrapper,
        (None, None) => return Ok(Vec::new()),
    };
    if wrapper == Wrapper::Find {
        return find::actions(invocation);
    }
    let mut words = Operands {
        rest: args,
        find_action,
    };
    match wrapper {
        Wrapper::Env => env(&mut words)?,
        Wrapper::Timeout => timeout(&mut words)?,
        Wrapper::Nice => nice(&mut words)?,
        Wrapper::Nohup => {
            words.flag("--")?;
        }
        Wrapper::Stdbuf => stdbuf(&mut words)?,
        Wrapper::Setsid => setsid(&mut words)?,
        Wrapper::Time if Path::new(program).is_absolute() => time(&mut words)?,
        Wrapper::Time | Wrapper::Open => return Err(Refusal::WrapperGrammar),
        Wrapper::Arch => arch(&mut words)?,
        Wrapper::Caffeinate => {
            caffeinate(&mut words)?;
            if words.rest.is_empty() {
                return Ok(Vec::new());
            }
        }
        Wrapper::Flock => {
            if !flock(&mut words)? {
                return Ok(Vec::new());
            }
        }
        Wrapper::Find => unreachable!("find was handled separately"),
    }
    Ok(vec![words.program()?])
}

/// Apply the same wrapper and dispatcher rules to Homebrew's GNU `g` names
/// and uutils' `uu-` names. Only known tools are mapped: stripping every
/// leading `g` would also change ordinary names such as `git` or `grep`.
fn gnu_name(name: &str) -> &str {
    const GNU_TOOLS: &[&str] = &[
        "env", "timeout", "nice", "nohup", "stdbuf", "xargs", "find", "time", "chroot", "runcon",
        "ed", "m4", "sed", "updatedb", "split", "install",
    ];
    name.strip_prefix('g')
        .or_else(|| name.strip_prefix("uu-"))
        .and_then(|rest| GNU_TOOLS.iter().find(|tool| **tool == rest))
        .copied()
        .unwrap_or(name)
}

/// How the analyzer treats a program named on a script's `#!` line.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Interpreter {
    /// `env`: the next word on the line names the program it starts.
    Env,
    /// A language interpreter or an ordinary program. The code it runs is
    /// the script file itself, which was checked as a program.
    Direct,
}

/// Classify a `#!` interpreter by its typed and canonical names. A wrapper
/// or dispatcher whose program comes from its arguments (`timeout`, `xargs`,
/// `sudo`, a multi-call binary) is refused. A shell may run the checked script.
pub(super) fn interpreter(typed: &Path, canonical: &Path) -> Result<Interpreter, Refusal> {
    let mut kind = Interpreter::Direct;
    for path in [typed, canonical] {
        let lower = basename(path)?.to_ascii_lowercase();
        let name = gnu_name(&lower);
        // On Linux, uv and Bun can hard-link installed libraries to writable
        // caches. An in-place cache write poisons the library without changing
        // the checked script or interpreter. Their macOS clone backends use
        // separate inodes, so this restriction applies only on Linux.
        #[cfg(target_os = "linux")]
        if [
            "python",
            "pypy",
            "micropython",
            "ipython",
            "node",
            "bun",
            "deno",
            "ruby",
            "perl",
            "php",
            "lua",
        ]
        .iter()
        .any(|runtime| name.starts_with(runtime))
        {
            return Err(Refusal::Dispatcher);
        }
        if name == "env" {
            kind = Interpreter::Env;
        } else if !language_interpreter(name)
            && (Wrapper::named(name).is_some() || dispatcher_name(name))
        {
            return Err(Refusal::Dispatcher);
        }
    }
    Ok(kind)
}

fn language_interpreter(name: &str) -> bool {
    const FAMILIES: &[&str] = &[
        "perl",
        "ruby",
        "node",
        "lua",
        "tclsh",
        "wish",
        "php",
        "pypy",
        "python",
        "micropython",
        "ipython",
        "pwsh",
        "ts-node",
    ];
    const NAMES: &[&str] = &[
        "nu",
        "jruby",
        "truffleruby",
        "guile",
        "racket",
        "sbcl",
        "runghc",
        "elixir",
        "escript",
        "kotlin",
        "scala",
        "groovy",
        "dart",
        "qjs",
        "tsx",
        "bun",
        "deno",
        "osascript",
        "r",
        "rscript",
        "julia",
        "irb",
        "expect",
        "sed",
    ];
    let unversioned = name.trim_end_matches(version_char);
    shell(name)
        || name.contains("awk")
        || FAMILIES.iter().any(|family| name.starts_with(family))
        || [name, unversioned].iter().any(|name| NAMES.contains(name))
}

fn basename(path: &Path) -> Result<&str, Refusal> {
    path.file_name()
        .and_then(|name| name.to_str())
        .ok_or(Refusal::ProgramPath)
}

impl Wrapper {
    fn named(name: &str) -> Option<Self> {
        Some(match name {
            "env" => Self::Env,
            "timeout" => Self::Timeout,
            "nice" => Self::Nice,
            "nohup" => Self::Nohup,
            "stdbuf" => Self::Stdbuf,
            "setsid" => Self::Setsid,
            "time" => Self::Time,
            "arch" => Self::Arch,
            "caffeinate" => Self::Caffeinate,
            "flock" => Self::Flock,
            "find" => Self::Find,
            "open" => Self::Open,
            _ => return None,
        })
    }
}

fn dispatcher(name: &str, args: &[Word], find_action: Option<FindAction>) -> Result<bool, Refusal> {
    let mut words = Operands {
        rest: args,
        find_action,
    };
    if name == "env" {
        return Ok(matches!(env(&mut words), Err(Refusal::Dispatcher)));
    }
    if name == "flock" {
        return Ok(matches!(flock(&mut words), Err(Refusal::Dispatcher)));
    }
    let runs_command = match name {
        "split" => Some(("--f", "--filter")),
        // GNU getopt prefers an exact `--strip` over `--strip-program`.
        "install" => Some(("--strip-", "--strip-program")),
        _ => None,
    };
    if let Some((shortest, full)) = runs_command {
        // Options may follow operands. Without a full option grammar we
        // cannot tell which words are consumed as values (including `--`),
        // or rule out an option produced by globbing or find substitution.
        return Ok(args.iter().any(|arg| {
            let option = arg
                .text
                .split_once('=')
                .map_or(arg.text.as_str(), |(name, _)| name);
            arg.glob
                || (find_action.is_some() && arg.text.contains("{}"))
                || (option.starts_with(shortest) && full.starts_with(option))
        }));
    }
    if name == "swift" {
        // A bare `swift` starts the REPL, `swift <file>` and `swift repl` run
        // code, and `swift <name>` can start a `swift-<name>` program. Only
        // these subcommands stay on the package's own build and tests.
        let Some(arg) = args.first() else {
            return Ok(true);
        };
        if find_action.is_some() && arg.text.contains("{}") {
            return Err(Refusal::FindSubstitution);
        }
        return Ok(arg.glob || !matches!(arg.text.as_str(), "build" | "test" | "package"));
    }
    Ok(dispatcher_name(name))
}

/// Programs that run code or another program chosen by their arguments, by
/// name family: the agent picks the spelling (`perl5.40.1`, `ruby3.2`,
/// `pwsh-preview`), and versioned or alternate names are common installs.
/// The fixed names below also match with a trailing version removed
/// (`guile3.0`, `emacs-29.1`). `name` is already in lowercase.
fn dispatcher_name(name: &str) -> bool {
    const FAMILIES: &[&str] = &[
        // Interpreters, including versioned and alternate names.
        "perl",
        "ruby",
        "node",
        "lua",
        "tclsh",
        "wish",
        "php",
        "pypy",
        "python",
        "micropython",
        "ipython",
        "pwsh",
        "ts-node",
        // Multi-call binaries, which run any of their applets.
        "busybox",
        "toybox",
        // Dynamic loaders and user-mode emulators, which run any program file
        // given to them. The `qemu-` prefix also refuses QEMU's other tools.
        "ld-linux",
        "ld.so",
        "ld-musl",
        "ld64.so",
        "dyld",
        "qemu-",
        // Wrappers that run a child program (`fakeroot-sysv`, `fakeroot-tcp`).
        "fakeroot",
        "proxychains",
    ];
    // Interpreter entry points, such as npm's `npx-cli.js` behind `npx`.
    const SCRIPT_SUFFIXES: &[&str] = &[".js", ".mjs", ".cjs", ".py", ".rb", ".pl", ".sh"];
    let unversioned = name.trim_end_matches(version_char);
    shell(name)
        || SCRIPT_SUFFIXES.iter().any(|suffix| name.ends_with(suffix))
        || FAMILIES.iter().any(|family| name.starts_with(family))
        || name.contains("coreutils")
        || name.contains("awk")
        || [name, unversioned].iter().any(|name| FIXED.contains(name))
}

fn version_char(c: char) -> bool {
    c.is_ascii_digit() || matches!(c, '.' | '-' | '_')
}

/// A shell, possibly versioned or with a suffix (`bash5.2`, `zsh-5.9`,
/// `bash-static`, `sh.distrib`): the whole name, or any part of it before a
/// `-` or `.`, ends in `sh`. `ssh` ends the same way but is not a shell.
fn shell(name: &str) -> bool {
    name.match_indices(['-', '.'])
        .map(|(end, _)| &name[..end])
        .chain([name])
        .any(|part| {
            let stem = part.trim_end_matches(version_char);
            stem.ends_with("sh") && stem != "ssh"
        })
}

/// Programs refused by exact name (or with a trailing version removed). This
/// is a list of known runners rather than an allowlist of reviewed programs
/// on purpose: the product accepts build tools, package managers and similar
/// programs that run project code under the card's warning ("an allowed
/// program can still start any child process with host access"), so the
/// "Always" offer stays open to them. Names here are the ones that exist to
/// run another program or code chosen by their arguments or files.
const FIXED: &[&str] = &[
    "docker",
    "podman",
    "nerdctl",
    "nix",
    "nix-shell",
    "nix-build",
    "sed",
    "gsed",
    "xargs",
    "parallel",
    "watch",
    "script",
    "sudo",
    "doas",
    "xcrun",
    "npx",
    "bunx",
    "uvx",
    "bun",
    "deno",
    "osascript",
    "r",
    "rscript",
    "irb",
    "julia",
    "jshell",
    "expect",
    // Interpreters, and editors and tools with a command to run code or a
    // shell command (`dc` and `ed` `!`, `m4` `syscmd`, `mlr` `system`,
    // `duckdb` `.shell`).
    "nu",
    "jruby",
    "truffleruby",
    "guile",
    "racket",
    "sbcl",
    "ghci",
    "runghc",
    "elixir",
    "erl",
    "escript",
    "java",
    "jrunscript",
    "kotlin",
    "scala",
    "groovy",
    "dart",
    "qjs",
    "tsx",
    "emacs",
    "dc",
    "ed",
    "m4",
    "mlr",
    "duckdb",
    // Version managers and secret injectors that run their arguments
    // (`rustup run`, `mise exec`, `direnv exec`, `op run --`).
    "rustup",
    "mise",
    "direnv",
    "asdf",
    "pyenv",
    "rbenv",
    "volta",
    "conda",
    "pixi",
    "poetry",
    "op",
    "doppler",
    // Schedulers and launchers that run a program later or elsewhere.
    "launchctl",
    "crontab",
    "automator",
    "shortcuts",
    // Wrappers whose child program and its arguments are not analyzed here.
    "sandbox-exec",
    "chroot",
    "taskset",
    "ionice",
    "chrt",
    "unshare",
    "systemd-run",
    "strace",
    "ltrace",
    "runuser",
    "su",
    "pkexec",
    "nsenter",
    "setpriv",
    "prlimit",
    "numactl",
    "firejail",
    "bwrap",
    "setarch",
    "runcon",
    "valgrind",
    "start-stop-daemon",
    "dbus-run-session",
    "xvfb-run",
    "faketime",
    "proot",
    "torsocks",
    "rlwrap",
    "unbuffer",
    "sshpass",
    "flatpak-spawn",
    "tini",
    "dtach",
    "pee",
    "chpst",
    "hyperfine",
    "entr",
    "watchexec",
    "perf",
    // moreutils and daemontools, which run their argument command.
    "ifne",
    "chronic",
    "lckdo",
    "vipe",
    "mispipe",
    "envdir",
    "softlimit",
    "setuidgid",
    "setlock",
    // Privilege tools and shells under other names.
    "run0",
    "sudo-rs",
    "powershell",
    "nushell",
    // Agents, session launchers and process wrappers that run a command.
    "ssh-agent",
    "dbus-launch",
    "catchsegv",
    "cgexec",
    "systemd-inhibit",
    "systemd-nspawn",
    "machinectl",
    "eatmydata",
    "trickle",
    "schedtool",
    "prime-run",
    "gamemoderun",
    "vglrun",
    "daemonize",
    // Schedulers: `systemctl --user` can link and start an agent-written
    // unit, and `at` and `batch` run their input later.
    "systemctl",
    "at",
    "batch",
    // Compiler wrappers, which run the compiler named in their arguments.
    "ccache",
    "sccache",
    "distcc",
    "libtool",
    // High-performance computing launchers.
    "mpirun",
    "mpiexec",
    "srun",
    // Emulators and recorders, which run any program file given to them.
    "box64",
    "wine",
    "rr",
    // Desktop launchers, which run a `.desktop` file's `Exec=` line.
    "xdg-open",
    "gio",
    "gtk-launch",
    // find and xargs replacements.
    "bfs",
    "xe",
    "rargs",
    // updatedb passes its find options through to find.
    "updatedb",
    "updatedb.findutils",
    // Environment runners and secret injectors that run their arguments.
    "pipenv",
    "pdm",
    "hatch",
    "tox",
    "nox",
    "mamba",
    "micromamba",
    "devbox",
    "guix",
    "flox",
    "bundle",
    "rake",
    "aws-vault",
    "sops",
    "chamber",
    "infisical",
    "envchain",
    "summon",
];

struct Operands<'a> {
    rest: &'a [Word],
    find_action: Option<FindAction>,
}

impl<'a> Operands<'a> {
    fn peek(&self) -> Option<&'a str> {
        self.rest.first().map(|word| word.text.as_str())
    }

    fn option(&self) -> Option<&'a str> {
        self.peek().filter(|word| word.starts_with('-'))
    }

    fn flag(&mut self, flag: &str) -> Result<bool, Refusal> {
        if self.peek() == Some(flag) {
            self.take()?;
            return Ok(true);
        }
        Ok(false)
    }

    fn take(&mut self) -> Result<&'a str, Refusal> {
        let (word, rest) = self.rest.split_first().ok_or(Refusal::WrapperGrammar)?;
        self.rest = rest;
        if word.glob {
            return Err(Refusal::WrapperGrammar);
        }
        if self.find_action.is_some() && word.text.contains("{}") {
            return Err(Refusal::FindSubstitution);
        }
        Ok(&word.text)
    }

    fn program(mut self) -> Result<Invocation<'a>, Refusal> {
        let program = self.take()?;
        if !Path::new(program).is_absolute() {
            return Err(Refusal::WrapperGrammar);
        }
        Ok(Invocation {
            program,
            args: self.rest,
            find_action: self.find_action,
        })
    }
}

fn assignment(text: &str) -> Result<(), Refusal> {
    let (name, _) = text.split_once('=').ok_or(Refusal::WrapperAssignment)?;
    // A list launch runs with no card, so only names known to be inert may
    // be set: a denylist keeps missing runtime names that load code from a
    // path the agent picks (`PYTHONPYCACHEPREFIX`, `GEM_PATH`, `JAVA_HOME`).
    // Any other name means the person approves the command on the card.
    if !assignment_name(name) || !aft_base::bash_env::is_inert_shell_env_name(name, true) {
        return Err(Refusal::WrapperAssignment);
    }
    Ok(())
}

fn env(words: &mut Operands<'_>) -> Result<(), Refusal> {
    while words.option().is_some() {
        match words.take()? {
            "--" => break,
            opt if env_split_string(opt) => return Err(Refusal::Dispatcher),
            // Every other option is refused, `-i` and `-u` in any spelling
            // included. `-i` and `-u PATH` remove the checked PATH, and a
            // bash child then searches a built-in PATH that can end in `.`.
            // Other names are refused too rather than judged one by one.
            _ => return Err(Refusal::WrapperGrammar),
        }
    }
    // env consumes every leading operand containing '=', not merely operands
    // that resemble shell assignments. A path with '=' is not a program here.
    while words.peek().is_some_and(|word| word.contains('=')) {
        assignment(words.take()?)?;
    }
    Ok(())
}

fn env_split_string(option: &str) -> bool {
    if option.starts_with("--") {
        let name = option.split_once('=').map_or(option, |(name, _)| name);
        return name.starts_with("--s") && "--split-string".starts_with(name);
    }
    for flag in option.trim_start_matches('-').chars() {
        match flag {
            'S' => return true,
            // These flags consume the rest of the option as an operand.
            'u' | 'C' | 'a' => return false,
            _ => {}
        }
    }
    false
}

fn timeout(words: &mut Operands<'_>) -> Result<(), Refusal> {
    while words.option().is_some() {
        match words.take()? {
            "-s" => nonempty(words.take()?)?,
            "-k" => duration(words.take()?)?,
            "--preserve-status" | "--foreground" | "-v" => {}
            opt if opt.starts_with("--signal=") => nonempty(&opt["--signal=".len()..])?,
            opt if opt.starts_with("--kill-after=") => duration(&opt["--kill-after=".len()..])?,
            _ => return Err(Refusal::WrapperGrammar),
        }
    }
    duration(words.take()?)
}

fn nice(words: &mut Operands<'_>) -> Result<(), Refusal> {
    while words.option().is_some() {
        match words.take()? {
            "-n" => integer(words.take()?)?,
            opt if opt.starts_with("--adjustment=") => integer(&opt["--adjustment=".len()..])?,
            legacy if digits(&legacy[1..]) => {}
            _ => return Err(Refusal::WrapperGrammar),
        }
    }
    Ok(())
}

fn stdbuf(words: &mut Operands<'_>) -> Result<(), Refusal> {
    while words.option().is_some() {
        match words.take()? {
            "-i" | "-o" | "-e" => nonempty(words.take()?)?,
            opt if ["-i", "-o", "-e"]
                .iter()
                .any(|prefix| opt.starts_with(prefix)) => {}
            opt if ["--input=", "--output=", "--error="]
                .iter()
                .any(|prefix| opt.starts_with(prefix)) =>
            {
                nonempty(opt.split_once('=').ok_or(Refusal::WrapperGrammar)?.1)?;
            }
            _ => return Err(Refusal::WrapperGrammar),
        }
    }
    Ok(())
}

fn setsid(words: &mut Operands<'_>) -> Result<(), Refusal> {
    while words.option().is_some() {
        if !matches!(
            words.take()?,
            "-c" | "-f" | "-w" | "--ctty" | "--fork" | "--wait"
        ) {
            return Err(Refusal::WrapperGrammar);
        }
    }
    Ok(())
}

fn time(words: &mut Operands<'_>) -> Result<(), Refusal> {
    while words.option().is_some() {
        match words.take()? {
            "--" => break,
            "-p" | "-l" | "-v" | "--portability" | "--verbose" => {}
            "-f" | "--format" => {
                words.take()?;
            }
            opt if opt.starts_with("--format=") => {}
            // `-o FILE` and `--output` write the report to any file the user
            // can write, outside the sandbox, and GNU `-f` chooses its text;
            // `-a` and `--append` only make sense with them. Refuse them all.
            _ => return Err(Refusal::WrapperGrammar),
        }
    }
    Ok(())
}

fn arch(words: &mut Operands<'_>) -> Result<(), Refusal> {
    while words.option().is_some() {
        match words.take()? {
            "-arch" => nonempty(words.take()?)?,
            "-e" => assignment(words.take()?)?,
            "-i386" | "-x86_64" | "-x86_64h" | "-arm64" | "-arm64e" | "-arm64_32" | "-ppc"
            | "-ppc64" => {}
            _ => return Err(Refusal::WrapperGrammar),
        }
    }
    Ok(())
}

fn caffeinate(words: &mut Operands<'_>) -> Result<(), Refusal> {
    while words.option().is_some() {
        match words.take()? {
            "-d" | "-i" | "-m" | "-s" | "-u" => {}
            "-t" | "-w" if digits(words.take()?) => {}
            _ => return Err(Refusal::WrapperGrammar),
        }
    }
    Ok(())
}

fn flock(words: &mut Operands<'_>) -> Result<bool, Refusal> {
    while words.option().is_some() {
        match words.take()? {
            "--" => break,
            "-s" | "-x" | "-n" | "-o" | "-u" => {}
            "-w" => duration(words.take()?)?,
            "-E" => integer(words.take()?)?,
            opt if flock_command(opt) => return Err(Refusal::Dispatcher),
            _ => return Err(Refusal::WrapperGrammar),
        }
    }
    let lock = words.take()?;
    if words.peek().is_some_and(flock_command) {
        return Err(Refusal::Dispatcher);
    }
    if words.rest.is_empty() && digits(lock) {
        return Ok(false);
    }
    // With a command, the lock is a file path, and flock creates that file
    // when it is missing: anywhere the user can write, outside the sandbox.
    Err(Refusal::WrapperGrammar)
}

fn flock_command(word: &str) -> bool {
    word == "--command"
        || word.starts_with("--command=")
        || word.strip_prefix('-').is_some_and(|short| {
            short
                .trim_start_matches(['s', 'x', 'n', 'o', 'u'])
                .starts_with('c')
        })
}

fn digits(text: &str) -> bool {
    !text.is_empty() && text.bytes().all(|byte| byte.is_ascii_digit())
}

fn integer(text: &str) -> Result<(), Refusal> {
    digits(text.strip_prefix(['+', '-']).unwrap_or(text))
        .then_some(())
        .ok_or(Refusal::WrapperGrammar)
}

fn nonempty(text: &str) -> Result<(), Refusal> {
    (!text.is_empty())
        .then_some(())
        .ok_or(Refusal::WrapperGrammar)
}

fn duration(text: &str) -> Result<(), Refusal> {
    let number = text.strip_suffix(['s', 'm', 'h', 'd']).unwrap_or(text);
    number
        .parse::<f64>()
        .is_ok_and(|value| value.is_finite() && value >= 0.0)
        .then_some(())
        .ok_or(Refusal::WrapperGrammar)
}
