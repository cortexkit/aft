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
    ]);
    f.programs("git foo; git -c core.pager=x log; cargo build; ssh -o ProxyCommand=x h; swift build; python-tool",
        &["bin/git", "bin/cargo", "bin/ssh", "bin/swift", "bin/python-tool"]);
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
        ("env -i @/bin/true", &["bin/env", "bin/true"][..]),
        ("env -u A -- NAME=v @/bin/prog", &["bin/env", "bin/prog"]),
        ("env NAME=v @/bin/prog", &["bin/env", "bin/prog"]),
        ("timeout -s TERM --signal=KILL -k 2 --kill-after=3s --preserve-status --foreground -v 5 @/bin/prog", &["bin/timeout", "bin/prog"]),
        ("nice -n 5 --adjustment=-1 -5 @/bin/prog", &["bin/nice", "bin/prog"]),
        ("nohup -- @/bin/prog", &["bin/nohup", "bin/prog"]),
        ("@/bin/stdbuf -oL -i 0 -eL --input=0 --output=L --error=0 @/bin/prog", &["bin/stdbuf", "bin/prog"]),
        ("@/bin/setsid -w -c -f --ctty --fork --wait @/bin/prog", &["bin/setsid", "bin/prog"]),
        ("@/bin/time -p -l -v -a -o /tmp/time -f '%e' -- @/bin/prog", &["bin/time", "bin/prog"]),
        ("@/bin/time --portability --verbose --append --output=/tmp/time --format '%e' @/bin/prog", &["bin/time", "bin/prog"]),
        ("arch -arch arm64 -x86_64 -e NAME=v @/bin/prog", &["bin/arch", "bin/prog"]),
        ("@/bin/timeout 5 @/bin/prog *.txt", &["bin/timeout", "bin/prog"]),
        ("nice @/bin/timeout 5 @/bin/prog", &["bin/nice", "bin/timeout", "bin/prog"]),
        ("find . -exec @/bin/a {} ';' -execdir @/bin/b {} +", &["bin/find", "bin/a", "bin/b"]),
        ("find . -name '-exec' -o '(' -name '*.txt' -ok @/bin/a before{}after ';' ')' -okdir @/bin/b {} ';'", &["bin/find", "bin/a", "bin/b"]),
        ("find . -exec @/bin/timeout 5 @/bin/prog before{}after ';'", &["bin/find", "bin/timeout", "bin/prog"]),
        ("caffeinate -d -i -m -s -u -t 5 -w 123 @/bin/prog", &["bin/caffeinate", "bin/prog"]),
        ("caffeinate -t 5", &["bin/caffeinate"]),
        ("flock -s -x -n -o -u -w 2.5 -E 99 -- lock @/bin/prog -c", &["bin/flock", "bin/prog"]),
        ("flock 9", &["bin/flock"]),
    ] {
        f.programs(script, paths);
    }
}

#[test]
fn typed_and_canonical_wrapper_names_are_both_authoritative() {
    use NotProvable::{ConflictingWrappers, Dispatcher, WrapperGrammar};
    let f = Fixture::new();
    f.add_tools(&["multicall", "prog", "env"]);
    symlink(f.path("bin/multicall"), f.path("bin/timeout")).unwrap();
    f.programs("timeout 5 @/bin/prog", &["bin/multicall", "bin/prog"]);
    f.refuses(&[("timeout opaque @/bin/prog", WrapperGrammar)]);
    symlink(f.path("bin/timeout"), f.path("bin/other")).unwrap();
    f.programs("other opaque @/bin/prog", &["bin/multicall"]);
    f.exe("another/timeout");
    symlink(f.path("another/timeout"), f.path("bin/nice")).unwrap();
    symlink(f.path("another/timeout"), f.path("bin/canonical-wrapper")).unwrap();
    f.refuses(&[("nice 5 @/bin/prog", ConflictingWrappers)]);
    f.programs(
        "canonical-wrapper 5 @/bin/prog",
        &["another/timeout", "bin/prog"],
    );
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
        ("env A=1 prog", WrapperGrammar),
        ("env @/bin/a=b @/bin/prog", WrapperAssignment),
        ("env NAME+=v @/bin/prog", WrapperAssignment),
        ("env LC_ALL=zh_TW.Big5 @/bin/prog", WrapperAssignment),
        ("env PERL5LIB=/p @/bin/exiftool x", WrapperAssignment),
        (
            "arch -e DYLD_INSERT_LIBRARIES=/tmp/x.dylib @/bin/prog",
            WrapperAssignment,
        ),
        ("env PATH=/p @/bin/prog", WrapperAssignment),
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
