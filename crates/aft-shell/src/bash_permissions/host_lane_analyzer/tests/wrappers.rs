use super::*;

#[test]
fn dispatchers_stay_one_shot_at_every_unwrap_level() {
    use NotProvable::Dispatcher;
    let f = Fixture::new();
    for interpreter in [
        "bash",
        "sh",
        "zsh",
        "dash",
        "fish",
        "ksh",
        "mksh",
        "csh",
        "tcsh",
        "pwsh",
        "docker",
        "podman",
        "nix",
        "nix-shell",
        "nix-build",
        "awk",
        "gawk",
        "mawk",
        "nawk",
        "sed",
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
        "python",
        "python3",
        "python3.11w",
        "node",
        "bun",
        "deno",
        "ruby",
        "perl",
        "php",
        "osascript",
    ] {
        f.exe(format!("bin/{interpreter}"));
        f.refuses(&[(&format!("{interpreter} ignored"), Dispatcher)]);
    }
    f.add_tools(&[
        "swift",
        "env",
        "flock",
        "timeout",
        "stdbuf",
        "true",
        "git",
        "cargo",
        "ssh",
        "python-tool",
    ]);
    symlink(f.path("bin/sh"), f.path("bin/ordinary-symlink")).unwrap();
    f.refuses(&[
        ("bash -c 'x'", Dispatcher),
        ("sh -c 'x'", Dispatcher),
        ("docker ps", Dispatcher),
        ("podman images", Dispatcher),
        ("nix eval", Dispatcher),
        ("awk 'BEGIN{}'", Dispatcher),
        ("sed s/a/b/", Dispatcher),
        ("swift run", Dispatcher),
        ("swift --version", Dispatcher),
        ("swift *", Dispatcher),
        ("env -iS'sh -c x' @/bin/true", Dispatcher),
        ("env --split-string='sh -c x' @/bin/true", Dispatcher),
        ("env --sp='sh -c x' @/bin/true", Dispatcher),
        ("flock /tmp/l -c 'x'", Dispatcher),
        ("flock --command x /tmp/l", Dispatcher),
        ("timeout 5 @/bin/sh -c x", Dispatcher),
        ("@/bin/stdbuf -oL @/bin/sh -c x", Dispatcher),
        ("ordinary-symlink", Dispatcher),
        // Every python* name is an interpreter family member.
        ("python-tool", Dispatcher),
    ]);
    f.programs(
        "git foo; git -c core.pager=x log; cargo build; ssh -o ProxyCommand=x h; swift build",
        &["bin/git", "bin/cargo", "bin/ssh", "bin/swift"],
    );
}

#[test]
fn closed_wrapper_grammars_record_wrappers_and_their_absolute_programs() {
    let f = Fixture::new();
    f.add_tools(&[
        "env",
        "true",
        "timeout",
        "nice",
        "nohup",
        "stdbuf",
        "setsid",
        "time",
        "arch",
        "caffeinate",
        "flock",
        "prog",
        "find",
        "a",
        "b",
    ]);
    for (script, paths) in [
        ("env -- CI=1 @/bin/prog", &["bin/env", "bin/prog"][..]),
        ("env NO_COLOR=1 @/bin/prog", &["bin/env", "bin/prog"]),
        ("timeout -s TERM --signal=KILL -k 2 --kill-after=3s --preserve-status --foreground -v 5 @/bin/prog", &["bin/timeout", "bin/prog"]),
        ("nice -n 5 --adjustment=-1 -5 @/bin/prog", &["bin/nice", "bin/prog"]),
        ("nohup -- @/bin/prog", &["bin/nohup", "bin/prog"]),
        ("@/bin/stdbuf -oL -i 0 -eL --input=0 --output=L --error=0 @/bin/prog", &["bin/stdbuf", "bin/prog"]),
        ("@/bin/setsid -w -c -f --ctty --fork --wait @/bin/prog", &["bin/setsid", "bin/prog"]),
        ("@/bin/time -p -l -v -f '%e' -- @/bin/prog", &["bin/time", "bin/prog"]),
        ("@/bin/time --portability --verbose --format '%e' --format=%e @/bin/prog", &["bin/time", "bin/prog"]),
        ("arch -arch arm64 -x86_64 -e CI=1 @/bin/prog", &["bin/arch", "bin/prog"]),
        ("@/bin/timeout 5 @/bin/prog *.txt", &["bin/timeout", "bin/prog"]),
        ("nice @/bin/timeout 5 @/bin/prog", &["bin/nice", "bin/timeout", "bin/prog"]),
        ("find . -exec @/bin/a {} ';' -execdir @/bin/b {} +", &["bin/find", "bin/a", "bin/b"]),
        ("find . -name '-exec' -o '(' -name '*.txt' -ok @/bin/a before{}after ';' ')' -okdir @/bin/b {} ';'", &["bin/find", "bin/a", "bin/b"]),
        ("find . -exec @/bin/timeout 5 @/bin/prog before{}after ';'", &["bin/find", "bin/timeout", "bin/prog"]),
        ("caffeinate -d -i -m -s -u -t 5 -w 123 @/bin/prog", &["bin/caffeinate", "bin/prog"]),
        ("caffeinate -t 5", &["bin/caffeinate"]),
        ("flock -s -x -n -o -u -w 2.5 -E 99 9", &["bin/flock"]),
        ("flock 9", &["bin/flock"]),
    ] {
        f.programs(script, paths);
    }
}

#[test]
fn wrapped_argument_scan_requires_approval_with_a_runtime_child_directory() {
    use crate::bash_permissions::scan::{capture_list_argument_targets, scan_with_project_root};

    let f = Fixture::new();
    f.add_tools(&["find", "prog"]);
    // The host lane passes a canonical project root to the argument capture.
    // macOS may spell a temporary directory through /var instead of /private/var.
    let root = f.root.path().canonicalize().unwrap();
    for (action, needs_card) in [("-execdir", true), ("-exec", false)] {
        let script = format!("find . {action} @/bin/prog item ';'");
        f.programs(&script, &["bin/find", "bin/prog"]);
        let command = f.command(&script);
        let (_, _, unknown) = capture_list_argument_targets(
            || scan_with_project_root(&command, &root, &root),
            &root,
            |_| false,
        );
        assert_eq!(unknown, needs_card, "{action}");
    }
}

#[test]
fn typed_and_canonical_wrapper_names_are_both_authoritative() {
    use NotProvable::{ConflictingWrappers, Dispatcher, RenamedProgram, WrapperGrammar};
    let f = Fixture::new();
    f.add_tools(&["multicall", "prog", "env"]);
    symlink(f.path("bin/multicall"), f.path("bin/timeout")).unwrap();
    // A valid invocation of the typed wrapper is unwrapped, then refused
    // because it is not the file's own name; invalid grammar is refused first.
    f.refuses(&[
        ("timeout 5 @/bin/prog", RenamedProgram),
        ("timeout opaque @/bin/prog", WrapperGrammar),
    ]);
    symlink(f.path("bin/timeout"), f.path("bin/other")).unwrap();
    f.refuses(&[("other opaque @/bin/prog", RenamedProgram)]);
    f.exe("another/timeout");
    symlink(f.path("another/timeout"), f.path("bin/nice")).unwrap();
    symlink(f.path("another/timeout"), f.path("bin/canonical-wrapper")).unwrap();
    f.refuses(&[
        ("nice 5 @/bin/prog", ConflictingWrappers),
        // The canonical name's grammar applies before the rename refusal.
        ("canonical-wrapper opaque @/bin/prog", WrapperGrammar),
        ("canonical-wrapper 5 @/bin/prog", RenamedProgram),
    ]);
    symlink(f.path("bin/env"), f.path("bin/nohup")).unwrap();
    f.refuses(&[("nohup -iS'x y'", Dispatcher)]);
}

#[test]
fn refuses_unknown_options_wrapper_globs_and_identity_substitution() {
    use NotProvable::*;
    let f = Fixture::new();
    f.add_tools(&[
        "env", "timeout", "stdbuf", "nice", "find", "open", "prog", "a", "arch", "exiftool",
        "swift",
    ]);
    f.refuses(&[
        ("timeout 5 prog", WrapperGrammar),
        ("@/bin/stdbuf -oL prog", WrapperGrammar),
        ("env CI=1 prog", WrapperGrammar),
        ("env @/bin/a=b @/bin/prog", WrapperAssignment),
        ("env NAME+=v @/bin/prog", WrapperAssignment),
        ("env LC_ALL=zh_TW.Big5 @/bin/prog", WrapperAssignment),
        ("env PERL5LIB=/p @/bin/exiftool x", WrapperAssignment),
        (
            "arch -e DYLD_INSERT_LIBRARIES=/tmp/x.dylib @/bin/prog",
            WrapperAssignment,
        ),
        ("env PATH=/p @/bin/prog", WrapperAssignment),
        // `-i` and `-u PATH` drop the checked PATH; other `-u` names and
        // spellings are refused as well rather than judged one by one.
        ("env -i @/bin/prog", WrapperGrammar),
        ("env -u PATH @/bin/prog", WrapperGrammar),
        ("env -u A -- NAME=v @/bin/prog", WrapperGrammar),
        ("env -uPATH @/bin/prog", WrapperGrammar),
        ("env --unset=PATH @/bin/prog", WrapperGrammar),
        ("env --ignore-environment @/bin/prog", WrapperGrammar),
        ("env - @/bin/prog", WrapperGrammar),
        ("timeout --bogus 5 @/bin/prog", WrapperGrammar),
        ("nice -n 5 @/bin/*", WrapperGrammar),
        ("find . -exec @/bin/a * ';'", FindGlob),
        ("find * -name x", FindGlob),
        (
            "find . -exec @/bin/timeout 5 @/bin/prog *.txt ';'",
            FindGlob,
        ),
        ("find . -exec @/bin/env {} ';'", FindSubstitution),
        (
            "find . -exec @/bin/timeout {} @/bin/prog ';'",
            FindSubstitution,
        ),
        (
            "find . -exec @/bin/timeout 5 @/bin/{} ';'",
            FindSubstitution,
        ),
        (
            "find . -exec @/bin/timeout 5 @/bin/env NAME={} @/bin/prog ';'",
            FindSubstitution,
        ),
        ("find . -exec @/bin/swift {} ';'", FindSubstitution),
        ("find . -exec @/bin/find . -name {} ';'", FindSubstitution),
        ("find . -exec @/bin/prog a +", WrapperGrammar),
        ("find . -unknown @/bin/prog", WrapperGrammar),
        ("open @/bin/prog", WrapperGrammar),
        ("open -a X", WrapperGrammar),
    ]);
}

#[test]
fn dispatcher_families_and_wrappers_that_start_children_stay_one_shot() {
    use NotProvable::Dispatcher;
    let f = Fixture::new();
    f.add_tools(&["timeout", "prog", "ssh"]);
    for name in [
        // Versioned and alternate interpreter spellings.
        "perl5.40.1",
        "perl5.40-x86_64-linux-gnu",
        "nodejs",
        "node22",
        "ruby3.2",
        "lua5.4",
        "luajit",
        "tclsh8.6",
        "wish8.6",
        "php8.3",
        "pypy3",
        "python3-dbg",
        "Rscript",
        "julia",
        "jshell",
        "expect",
        "gawkbug",
        // Shells, including versioned names and other letter case.
        "ash",
        "yash",
        "bash5.2",
        "Zsh",
        "pwsh-preview",
        // Multi-call binaries and dynamic loaders.
        "busybox",
        "toybox",
        "coreutils",
        "ld-linux-x86-64.so.2",
        "ld.so",
        "ld-musl-x86_64.so.1",
        "dyld",
        // Wrappers whose child program is not analyzed.
        "sandbox-exec",
        "chroot",
        "taskset",
        "ionice",
        "unshare",
        "systemd-run",
        "strace",
        "ltrace",
        "runuser",
        "su",
        "nsenter",
        "setpriv",
        "prlimit",
        "numactl",
        "firejail",
        "bwrap",
    ] {
        f.exe(format!("bin/{name}"));
        f.refuses(&[
            (&format!("{name} ignored"), Dispatcher),
            (&format!("@/bin/{name} ignored"), Dispatcher),
            (&format!("timeout 5 @/bin/{name} @/bin/prog"), Dispatcher),
        ]);
    }
    // The canonical file name counts as well as the typed one.
    f.exe("lib/perl5.40.1");
    symlink(f.path("lib/perl5.40.1"), f.path("bin/plain")).unwrap();
    f.refuses(&[("plain -e x", Dispatcher)]);
    // A name ending in "sh" that is not a shell keeps its current treatment.
    f.programs("ssh host", &["bin/ssh"]);
}

#[test]
fn suffixed_spellings_runners_and_script_entry_points_stay_one_shot() {
    use NotProvable::Dispatcher;
    let f = Fixture::new();
    f.add_tools(&["timeout", "prog", "ssh-keygen"]);
    for name in [
        // Spellings of shells, interpreters and wrappers already on the list.
        "bash-static",
        "zsh-static",
        "sh.distrib",
        "micropython",
        "ipython3",
        "fakeroot-sysv",
        "proxychains4",
        // Script-suffixed entry points, such as npm's `npx-cli.js`.
        "npx-cli.js",
        "cli.mjs",
        "cli.cjs",
        "tool.py",
        "tool.rb",
        "tool.pl",
        "tool.sh",
        // Process wrappers and emulators.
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
        "qemu-x86_64",
        "qemu-aarch64-static",
        // Version managers and secret injectors that run their arguments.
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
        // Schedulers, launchers and container runtimes.
        "launchctl",
        "crontab",
        "automator",
        "shortcuts",
        "nerdctl",
        // Interpreters and editors, including versioned names.
        "nu",
        "jruby",
        "truffleruby",
        "guile",
        "guile3.0",
        "racket",
        "sbcl",
        "ghci",
        "ghci-9.4.7",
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
        "ts-node",
        "emacs",
        "emacs-29.1",
        "dc",
        "ed",
        "m4",
        "mlr",
        "duckdb",
    ] {
        f.exe(format!("bin/{name}"));
        f.refuses(&[
            (&format!("@/bin/{name} ignored"), Dispatcher),
            (&format!("timeout 5 @/bin/{name} @/bin/prog"), Dispatcher),
        ]);
    }
    f.programs("ssh-keygen -l", &["bin/ssh-keygen"]);
}

#[test]
fn swift_runs_only_its_build_and_test_subcommands() {
    use NotProvable::Dispatcher;
    let f = Fixture::new();
    f.add_tools(&["swift"]);
    f.refuses(&[
        ("swift", Dispatcher),
        ("swift x.swift", Dispatcher),
        ("swift ./x.swift", Dispatcher),
        ("swift repl", Dispatcher),
        ("swift helper", Dispatcher),
    ]);
    f.programs(
        "swift build; swift test; swift package resolve",
        &["bin/swift"],
    );
}

#[test]
fn a_program_typed_under_another_name_never_gets_always() {
    use NotProvable::RenamedProgram;
    let f = Fixture::new();
    f.add_tools(&["timeout"]);
    // `ls` and `cat` are two names of one multi-call binary, which picks its
    // behaviour from the name it was started under.
    f.exe("lib/multicall");
    symlink(f.path("lib/multicall"), f.path("bin/ls")).unwrap();
    symlink(f.path("lib/multicall"), f.path("bin/cat")).unwrap();
    f.refuses(&[
        ("ls -l", RenamedProgram),
        ("cat x", RenamedProgram),
        ("@/bin/ls -l", RenamedProgram),
        ("timeout 5 @/bin/cat x", RenamedProgram),
    ]);
    // Under its own name, the grant covers exactly the name that was approved.
    f.programs("@/lib/multicall x", &["lib/multicall"]);
    // A link that keeps the file's name is not a rename.
    f.exe("real/tool");
    symlink(f.path("real/tool"), f.path("bin/tool")).unwrap();
    f.programs("tool", &["real/tool"]);
}

#[test]
fn wrapper_assignments_accept_only_inert_names() {
    use NotProvable::WrapperAssignment;
    let f = Fixture::new();
    f.add_tools(&["env", "arch", "git", "cargo", "go"]);
    for assignment in [
        "GIT_CONFIG_COUNT=1",
        "GIT_CONFIG_KEY_0=core.pager",
        "GIT_CONFIG_VALUE_0=./evil",
        "GIT_SSH_COMMAND=./evil",
        "RUSTC_WRAPPER=./evil",
        "RUSTC_WORKSPACE_WRAPPER=./evil",
        "MAKEFLAGS=x",
        "CC=./evil",
        "CXX=./evil",
        "GOFLAGS=-toolexec=./evil",
        "OPENSSL_CONF=./evil.cnf",
        "OPENSSL_MODULES=./evil",
        "LUA_INIT=@./evil.lua",
        "LUA_INIT_5_4=@./evil.lua",
        "VIMINIT=x",
        "CMAKE_C_COMPILER_LAUNCHER=./evil",
        "CMAKE_CXX_COMPILER_LAUNCHER=./evil",
        "CCACHE_PREFIX=./evil",
        "HOME=/elsewhere",
        // Names no denylist covered: each makes a runtime load code or
        // configuration from a path the agent picks.
        "PYTHONPYCACHEPREFIX=./pyc",
        "GEM_PATH=./gems",
        "JAVA_HOME=./jdk",
        "GOROOT=./go",
        "DOTNET_STARTUP_HOOKS=./hook.dll",
        "RIPGREP_CONFIG_PATH=./rgrc",
        // Not known to be inert, so it is refused too.
        "CMAKE_BUILD_TYPE=Release",
    ] {
        f.refuses(&[
            (
                &format!("env {assignment} @/bin/git log"),
                WrapperAssignment,
            ),
            (
                &format!("arch -e {assignment} @/bin/cargo build"),
                WrapperAssignment,
            ),
        ]);
    }
    f.programs(
        "env CI=1 NO_COLOR=1 @/bin/cargo build",
        &["bin/env", "bin/cargo"],
    );
}
