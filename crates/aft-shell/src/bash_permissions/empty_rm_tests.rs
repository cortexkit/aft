use std::borrow::Cow;
use std::fs;
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

use crate::bash_permissions::{guard_empty_paths as guard, guard_empty_paths_with_home};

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
        "rm -rf /tmp/x # $D/",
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
        (
            "D=; rm -rf first-safe-name ${D}/ last-safe-name",
            "/",
            Some(top),
        ),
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
fn empty_rm_only_interposes_written_paths_on_suspicious_direct_calls() {
    for script in [
        "rm file",
        "rm -rf node_modules",
        "rm -rf /tmp/x",
        "rm -rf /workspace/build",
        "rm -rf /workspace /build /data /app /tmp /mnt",
        "rm -rf '/usr/*' /usr/\\* '/usr'/\"*\"",
        "rm -rf '/.*' /usr/.*",
        r"rm -rf '~' '~/somewhere' \~/x",
        "rm -rf '$HOME' \\$HOME",
        "cd / && rm -rf usr",
        "sudo rm -rf /",
        "command rm -rf /",
        "/bin/rm -rf /",
        "\\rm -rf /",
        "printf '%s' 'rm -rf /'",
        "rm -rf /; rm() { printf custom; }",
    ] {
        assert!(
            matches!(guard_empty_paths_with_home(script, Some("/home/agent")), Cow::Borrowed(s) if s == script),
            "{script}"
        );
    }
}

#[test]
fn empty_rm_refuses_written_paths_without_reaching_the_stand_in() {
    let f = Fixture::new();
    let root = "the whole computer";
    let system = "a system folder of this computer";
    let home = "the home folder or lies above it";
    let contents = "everything in the home folder";
    let path = f.home.display();
    let parent = f.home.parent().unwrap().display();
    let explicit_home = format!("rm -rf '{path}'");
    let explicit_parent = format!("rm -rf '{parent}'");
    let mut cases = vec![
        ("rm -rf /", "/", root),
        ("rm -rf /*", "/*", root),
        ("rm -rf -- '//./'", "//./", root),
        ("rm /usr/.. -rf", "/usr/..", root),
        ("rm -rf -- leaf '/./usr' another-leaf", "/./usr", system),
        ("rm -rf /lib32", "/lib32", system),
        ("rm '/var'/* -rf", "/var/*", system),
        ("rm -rf ~", "~", home),
        ("rm -rf ~/", "~/", home),
        ("rm -rf -- ~/*", "~/*", contents),
        ("rm -rf ~/.*", "~/.*", contents),
        ("rm -rf \"$HOME\"", "$HOME", home),
        ("rm -rf $HOME/*", "$HOME/*", contents),
        ("rm -rf \"${HOME}/\"*", "${HOME}/*", contents),
        ("rm -rf -- one ~/nested/../ two", "~/nested/../", home),
    ];
    let path = path.to_string();
    let parent = parent.to_string();
    cases.extend([
        (explicit_home.as_str(), path.as_str(), home),
        (explicit_parent.as_str(), parent.as_str(), home),
    ]);
    #[cfg(target_os = "macos")]
    cases.push(("rm -rf /Volumes/*", "/Volumes/*", system));
    for shell in shells() {
        for &(script, operand, reason) in &cases {
            let result = f.run(shell, &guard_empty_paths_with_home(script, Some(&path)));
            let label = format!("{shell:?}: {script}: {result:?}");
            assert_eq!(result.status.code(), Some(1), "{label}");
            assert!(result.stdout.is_empty(), "{label}");
            assert_eq!(
                result.stderr,
                format!("rm: \"{operand}\" is {reason}, so nothing was deleted.\n").as_bytes(),
                "{label}"
            );
        }
    }
}

#[test]
fn empty_rm_uses_the_launch_home_for_written_paths_but_respects_later_changes() {
    let f = Fixture::new();
    let home = f.home.to_str().unwrap();
    let parent = f.home.parent().unwrap().to_str().unwrap();
    let plain = format!("rm -rf '{parent}'");
    let changed = format!("HOME=/different/home; {plain}");
    assert!(matches!(
        guard_empty_paths_with_home(&plain, Some("/different/home")),
        Cow::Borrowed(_)
    ));
    for shell in shells() {
        let output = f.run(shell, &guard_empty_paths_with_home(&plain, Some(home)));
        assert_eq!(output.status.code(), Some(1), "{shell:?}: {output:?}");
        assert!(output.stdout.is_empty(), "{shell:?}: {output:?}");
        let output = f.run(shell, &guard_empty_paths_with_home(&changed, Some(home)));
        assert!(output.status.success(), "{shell:?}: {output:?}");
        assert_eq!(
            output.stdout,
            format!("stand-in\0-rf\0{parent}\0").as_bytes()
        );
    }
}

#[test]
fn empty_rm_written_refusal_leaves_other_calls_and_custom_functions_alone() {
    let f = Fixture::new();
    for shell in shells() {
        let script = "false && rm -rf /; rm '/usr/*' /tmp/x -rf";
        let output = f.run(shell, &guard(script));
        assert!(output.status.success(), "{shell:?}: {output:?}");
        assert_eq!(output.stdout, b"stand-in\0/usr/*\0/tmp/x\0-rf\0");
        assert!(output.stderr.is_empty(), "{shell:?}: {output:?}");

        let script = "rm() { printf '%s' \"$*\"; }; rm -rf /";
        let output = f.run(shell, &guard(script));
        assert!(output.status.success(), "{shell:?}: {output:?}");
        assert_eq!(output.stdout, b"-rf /");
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
