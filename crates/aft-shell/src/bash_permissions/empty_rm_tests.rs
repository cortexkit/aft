use std::borrow::Cow;
use std::fs;
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

use crate::bash_permissions::guard_empty_paths as guard;

struct Fixture {
    _temp: tempfile::TempDir,
    work: PathBuf,
    home: PathBuf,
    bin: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let work = root.join("work");
        let home = root.join("home folder");
        let bin = root.join("bin");
        for dir in [&work, &home, &bin] {
            fs::create_dir(dir).unwrap();
        }
        fs::create_dir(work.join("many")).unwrap();
        let rm = bin.join("rm");
        fs::write(
            &rm,
            "#!/bin/sh\nif [ \"${COPY_INPUT-}\" = yes ]; then IFS= read -r line; printf 'input:%s\\n' \"$line\" >&2; fi\nprintf 'stand-in\\000'; for arg do printf '%s\\000' \"$arg\"; done; exit \"${RM_EXIT-0}\"\n",
        )
        .unwrap();
        fs::set_permissions(rm, fs::Permissions::from_mode(0o700)).unwrap();
        Self {
            _temp: temp,
            work,
            home,
            bin,
        }
    }

    fn run(&self, shell: &Path, script: &str) -> Output {
        // Never allow an executable search outside the stand-in directory.
        let mut child = Command::new(shell)
            .args([
                "-c",
                &format!("PATH=${{TEST_BIN:?}}; export PATH; {script}"),
            ])
            .env_clear()
            .env("TEST_BIN", &self.bin)
            .env("PATH", &self.bin)
            .env("HOME", &self.home)
            .env("ZDOTDIR", &self.home)
            .current_dir(&self.work)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        if let Err(error) = child.stdin.take().unwrap().write_all(b"stdin line\n") {
            assert_eq!(error.kind(), std::io::ErrorKind::BrokenPipe);
        }
        child.wait_with_output().unwrap()
    }
}

fn shells() -> impl Iterator<Item = &'static Path> {
    [
        Some(Path::new("/bin/bash")),
        Some(Path::new("/bin/sh")),
        ["/bin/zsh", "/usr/bin/zsh"]
            .into_iter()
            .map(Path::new)
            .find(|path| path.is_file()),
    ]
    .into_iter()
    .flatten()
}

#[test]
fn empty_rm_guard_selects_only_direct_rm_with_expansion_then_slash() {
    for script in [
        "rm -rf $D/*",
        "rm -rf -- \"$D\"/x",
        "rm -rf -- \"$D/x\"",
        "rm ${D}/",
        "rm $(printf '')/*",
        "rm `printf ''`/*",
        "'rm' ${D}'/x'",
        "rm > output $D/x",
        "rm <<EOF $D/x\nbody\nEOF\n",
        "rm safe; f() { rm $D/x; }; f",
    ] {
        let guarded = guard(script);
        assert!(guarded.starts_with("rm() { "), "{script}");
        assert!(guarded.ends_with(script), "{script}");
    }
    for script in [
        "rm -rf /* # $D/",
        "rm '$D/'",
        r"rm \$D/",
        "rm prefix$D/x",
        "rm $A$B/x",
        "rm $D /x",
        "rm $D",
        "rm > $D/x",
        "rm \"${D}\\\"/x\"",
        "rm \"${D}\\/x\"",
        "command rm $D/x",
        "/bin/rm $D/x",
        "sudo rm $D/x",
        "xargs rm $D/x",
        "printf '%s' 'rm $D/x'",
        "cat <<'EOF'\nrm $D/x\nEOF\n",
        "rm $D/x; rm() { printf custom; }",
        "function rm { printf custom; }; rm $D/x",
    ] {
        assert!(
            matches!(guard(script), Cow::Borrowed(s) if s == script),
            "{script}"
        );
    }
}

fn diagnostic(word: &str, reason: &str) -> String {
    format!("rm: \"{word}\" is {reason}, so nothing was deleted. (AFT checks this when a path begins with a variable, because an empty one makes it start at /.)\n")
}

#[test]
fn empty_rm_refuses_the_whole_invocation_in_real_shells() {
    let f = Fixture::new();
    let parent = format!("{}/", f.home.parent().unwrap().display());
    let home = format!("{}/", f.home.display());
    let top = "a top folder of this computer";
    let home_or_above = "the home folder or lies above it";
    let cases = [
        // `set -f` means something else in zsh.
        ("D=; set -o noglob; rm -rf $D/*", "/*", Some(top)),
        ("D=; rm -rf $D/*", "", None),
        ("D=; rm -rf first-safe-name ${D}/ /etc", "/", Some(top)),
        (
            "D=; rm -- safe \"$D\"/Applications",
            "/Applications",
            Some(top),
        ),
        ("D=/; ( rm ${D}/etc )", "//etc", Some(top)),
        ("D=; f() { rm \"${D}/./etc//\"; }; f", "/./etc//", Some(top)),
        ("true && rm $(printf '')/var", "/var", Some(top)),
        ("rm `printf ''`/var", "/var", Some(top)),
        ("D=; printf unused | rm $D/Users/", "/Users/", Some(top)),
        ("D=; rm $D/tmp/../etc", "/tmp/../etc", Some(top)),
        ("D=$HOME; rm -rf \"$D\"/", &home, Some(home_or_above)),
        ("D=${HOME%/*}; rm \"$D\"/", &parent, Some(home_or_above)),
        (
            "D=..; rm \"$D\"/home\\ folder",
            "../home folder",
            Some(home_or_above),
        ),
        ("D=..; rm \"$D\"//.", "..//.", Some(home_or_above)),
        (
            "D='//etc'; set -eu; rm ${D}/; printf unexpected",
            "//etc/",
            Some(top),
        ),
        (
            "HOME=\"$HOME\nline\"; rm \"$HOME\"/",
            "",
            Some(home_or_above),
        ),
    ];
    for shell in shells() {
        for (case, word, reason) in cases {
            let script =
                format!("if (set -o pipefail) 2>/dev/null; then set -o pipefail; fi; {case}");
            let result = f.run(shell, &guard(&script));
            let label = format!("{shell:?}: {script}: {result:?}");
            if let Some(reason) = reason {
                let display = if word.is_empty() {
                    format!("{}?line/", f.home.display())
                } else {
                    word.to_owned()
                };
                assert_eq!(result.status.code(), Some(1), "{label}");
                assert!(result.stdout.is_empty(), "{label}");
                assert_eq!(
                    result.stderr,
                    diagnostic(&display, reason).as_bytes(),
                    "{label}"
                );
            } else {
                // Root glob contents differ by machine, but every match is top-level.
                assert_eq!(result.status.code(), Some(1), "{label}");
                assert!(result.stdout.is_empty(), "{label}");
                let stderr = String::from_utf8_lossy(&result.stderr);
                assert!(stderr.starts_with("rm: \"/"), "{label}");
                assert!(stderr.contains(top), "{label}");
                assert_eq!(stderr.lines().count(), 1, "{label}");
            }
        }
    }
}

#[test]
fn empty_rm_forwards_safe_arguments_exit_status_and_io_unchanged() {
    let f = Fixture::new();
    for shell in shells() {
        for script in [
            "D=$HOME; COPY_INPUT=yes RM_EXIT=17 rm -rf -- \"$D\"/leaf '-n' 'with space' 'with\nnewline'",
            "D=relative; COPY_INPUT=yes RM_EXIT=17 rm -if -- \"$D\"/leaf '-'",
            "D=${HOME}suffix; COPY_INPUT=yes RM_EXIT=17 rm \"$D\"/leaf",
        ] {
            let actual = f.run(shell, &guard(script));
            let native = f.run(shell, script);
            assert_eq!(actual.status.code(), Some(17), "{shell:?}: {actual:?}");
            assert_eq!(actual.stdout, native.stdout, "{shell:?}: {script}");
            assert_eq!(actual.stderr, b"input:stdin line\n", "{shell:?}: {script}");
        }
        let script = "set -u; D=.; __aft_rm_path='keep me'; rm \"$D\"/leaf; printf '%s\\000' \"$__aft_rm_path\"";
        assert_eq!(
            f.run(shell, &guard(script)).stdout,
            b"stand-in\0./leaf\0keep me\0"
        );
        let script = "D=.; if [ -n \"${ZSH_VERSION-}\" ]; then setopt NULL_GLOB; elif [ -n \"${BASH_VERSION-}\" ]; then shopt -s nullglob; else exit 0; fi; rm -rf \"$D\"/missing*";
        let actual = f.run(shell, &guard(script));
        let native = f.run(shell, script);
        assert_eq!(actual.status, native.status, "{shell:?}: {actual:?}");
        assert_eq!(actual.stdout, native.stdout, "{shell:?}: {actual:?}");
        assert_eq!(actual.stderr, native.stderr, "{shell:?}: {actual:?}");
    }
}

#[test]
fn empty_rm_forwards_thousands_of_glob_matches_in_order() {
    let f = Fixture::new();
    for idx in 0..2500 {
        fs::File::create(
            f.work
                .join(format!("many/{idx:04} name with spaces\nand a line break")),
        )
        .unwrap();
    }
    for shell in shells() {
        let script = "D=.; rm -rf \"$D\"/many/*";
        let actual = f.run(shell, &guard(script));
        let native = f.run(shell, script);
        assert!(actual.status.success(), "{shell:?}: {:?}", actual.stderr);
        assert_eq!(
            actual.stdout.iter().filter(|&&b| b == 0).count(),
            2502,
            "{shell:?}"
        );
        assert!(actual.stdout == native.stdout, "{shell:?}: argv changed");
        assert!(actual.stderr.is_empty(), "{shell:?}: {:?}", actual.stderr);
    }
}
