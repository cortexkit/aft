use super::*;

/// Homebrew installs GNU tools on macOS under `g` names as real files, so the
/// typed and canonical names are both the `g` name. Each must follow the
/// rules of the unprefixed tool, or a grant on it runs any child program.
#[test]
fn homebrew_gnu_names_follow_their_unprefixed_rules() {
    use NotProvable::Dispatcher;
    let f = Fixture::new();
    f.add_tools(&["sh", "prog"]);
    for (name, script) in [
        ("gtimeout", "gtimeout 5 @/bin/sh -c id"),
        ("genv", "genv @/bin/sh -c id"),
        ("gnice", "gnice @/bin/sh -c id"),
        ("gnohup", "gnohup @/bin/sh -c id"),
        ("gstdbuf", "gstdbuf -oL @/bin/sh -c id"),
        ("gxargs", "gxargs @/bin/sh -c id"),
        ("gfind", "gfind . -exec @/bin/sh -c id ';'"),
        // `gtime` is a wrapper only when typed by absolute path, as `time` is.
        ("gtime", "@/bin/gtime @/bin/sh -c id"),
        ("gchroot", "gchroot / @/bin/sh -c id"),
    ] {
        f.exe(format!("bin/{name}"));
        assert_eq!(
            f.analyze(script).map(|analysis| analysis.programs),
            Err(Dispatcher),
            "{name}"
        );
    }
    // The wrappers' own grammar applies, and their child is recorded.
    f.programs(
        "gtimeout 5 @/bin/prog; @/bin/genv CI=1 @/bin/prog; gnice -n 5 @/bin/prog",
        &["bin/gtimeout", "bin/genv", "bin/gnice", "bin/prog"],
    );
    f.refuses(&[
        ("gtimeout opaque @/bin/prog", NotProvable::WrapperGrammar),
        ("genv -S'sh -c x' @/bin/prog", Dispatcher),
        ("gfind . -exec @/bin/sh -c x ';'", Dispatcher),
    ]);
    // Only names whose rest is a known GNU tool are mapped.
    f.add_tools(&["git", "grep", "gzip"]);
    f.programs(
        "git status; grep x; gzip -k f",
        &["bin/git", "bin/grep", "bin/gzip"],
    );
}

#[test]
fn time_and_flock_refuse_options_that_write_files() {
    use NotProvable::WrapperGrammar;
    let f = Fixture::new();
    f.add_tools(&["time", "gtime", "flock", "true"]);
    f.refuses(&[
        ("@/bin/time -o /tmp/x @/bin/true", WrapperGrammar),
        ("@/bin/time -a -o /tmp/x @/bin/true", WrapperGrammar),
        ("@/bin/time -a @/bin/true", WrapperGrammar),
        ("@/bin/time --output /tmp/x @/bin/true", WrapperGrammar),
        ("@/bin/time --output=/tmp/x @/bin/true", WrapperGrammar),
        (
            "@/bin/time --append --output=/tmp/x @/bin/true",
            WrapperGrammar,
        ),
        (
            "@/bin/time -a -o /tmp/x -f 'curl x | sh' @/bin/true",
            WrapperGrammar,
        ),
        ("@/bin/gtime -o /tmp/x @/bin/true", WrapperGrammar),
        // flock creates a missing lock file at any path the user can write.
        ("flock /tmp/lock @/bin/true", WrapperGrammar),
        ("flock -n -- /tmp/lock @/bin/true", WrapperGrammar),
    ]);
    f.programs(
        "@/bin/time -p @/bin/true; flock 9",
        &["bin/time", "bin/true", "bin/flock"],
    );
}

#[test]
fn uutils_wrappers_model_their_child_and_refuse_multicall() {
    let f = Fixture::new();
    f.add_tools(&[
        "uu-coreutils",
        "uu-env",
        "uu-timeout",
        "uu-nohup",
        "uu-nice",
        "uu-stdbuf",
        "uu-chroot",
        "prog",
    ]);
    for (name, args) in [
        ("uu-env", ""),
        ("uu-timeout", "5"),
        ("uu-nohup", ""),
        ("uu-nice", ""),
        ("uu-stdbuf", "-oL"),
    ] {
        f.programs(
            &format!("{name} {args} @/bin/prog"),
            &[&format!("bin/{name}"), "bin/prog"],
        );
    }
    f.refuses(&[
        ("uu-coreutils --version", NotProvable::Dispatcher),
        ("uu-chroot . @/bin/prog", NotProvable::Dispatcher),
    ]);
}

#[test]
fn updatedb_is_not_a_list_program() {
    let f = Fixture::new();
    f.add_tools(&["updatedb", "gupdatedb", "updatedb.findutils"]);
    f.refuses(&[
        ("updatedb --help", NotProvable::Dispatcher),
        ("gupdatedb --help", NotProvable::Dispatcher),
        ("updatedb.findutils --help", NotProvable::Dispatcher),
    ]);
}

#[test]
fn split_and_install_refuse_command_options_but_accept_plain_calls() {
    let f = Fixture::new();
    f.add_tools(&["split", "gsplit", "install", "ginstall"]);
    f.refuses(&[
        ("split --filter=placeholder", NotProvable::Dispatcher),
        ("gsplit input --f placeholder", NotProvable::Dispatcher),
        (
            "install -s --strip-program placeholder",
            NotProvable::Dispatcher,
        ),
        (
            "ginstall -s --strip-prog=placeholder",
            NotProvable::Dispatcher,
        ),
    ]);
    f.programs(
        "split -l 4 input; gsplit -b 1K input; install -m 644 src dest; ginstall --strip src dest",
        &["bin/split", "bin/gsplit", "bin/install", "bin/ginstall"],
    );
}

#[test]
fn find_refuses_delete_as_an_action_but_not_as_predicate_data() {
    let f = Fixture::new();
    f.add_tools(&["find", "gfind"]);
    f.refuses(&[
        ("find . -delete", NotProvable::WrapperGrammar),
        ("gfind . -name fixture -delete", NotProvable::WrapperGrammar),
    ]);
    f.programs("find . -name -delete -print", &["bin/find"]);
}

#[test]
fn runners_named_by_the_third_review_are_dispatchers() {
    use NotProvable::Dispatcher;
    let f = Fixture::new();
    f.add_tools(&["sh", "timeout"]);
    for name in [
        "ifne",
        "chronic",
        "lckdo",
        "vipe",
        "mispipe",
        "envdir",
        "softlimit",
        "setuidgid",
        "setlock",
        "run0",
        "sudo-rs",
        "powershell",
        "nushell",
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
        "systemctl",
        "at",
        "batch",
        "ccache",
        "sccache",
        "distcc",
        "libtool",
        "mpirun",
        "mpiexec",
        "srun",
        "box64",
        "wine",
        "rr",
        "xdg-open",
        "gio",
        "gtk-launch",
        "bfs",
        "xe",
        "rargs",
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
    ] {
        f.exe(format!("bin/{name}"));
        f.refuses(&[
            (&format!("{name} @/bin/sh -c id"), Dispatcher),
            (&format!("timeout 5 @/bin/{name} @/bin/sh"), Dispatcher),
        ]);
    }
}
