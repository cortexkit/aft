use super::*;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

struct Folders {
    _temp: tempfile::TempDir,
    work: PathBuf,
    home: PathBuf,
}

impl Folders {
    fn new() -> Self {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let work = root.join("working folder");
        let home = root.join("home folder");
        fs::create_dir(&work).unwrap();
        fs::create_dir(&home).unwrap();
        fs::create_dir(home.join("somewhere")).unwrap();
        Self {
            _temp: temp,
            work,
            home,
        }
    }

    fn run(&self, shell: &Path, script: &str) -> Output {
        Command::new(shell)
            .args(["-c", script])
            .env_clear()
            .env("HOME", &self.home)
            .env("ZDOTDIR", &self.home)
            .current_dir(&self.work)
            .output()
            .unwrap()
    }

    fn diagnostic(&self) -> String {
        format!(
            "cd: the folder's name is empty, so this command stays in {}. (AFT keeps a cd without a name from going to the home folder.)\n",
            self.work.display()
        )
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
fn empty_cd_in_real_shells_fails_without_changing_folder() {
    let folders = Folders::new();
    let cases = [
        "D=; cd $D",
        "D=; cd ${D}",
        "cd $(printf '')",
        "cd `printf ''`",
        "A= B=; cd $A$B",
        "D=; cd -P -- $D",
        "set -u; cd ${AFT_CD_UNSET-}",
        "D=; ( cd $D )",
        "D=; value=$(cd $D) && printf 'unexpected success'",
        "D=; f() { cd $D; }; f",
        "D=; for item in one; do cd $D; done",
        "D=; true && cd $D && printf 'unexpected success'",
        "# keep the first line a comment\nD=; cd $D",
        "cat <<'EOF'\nheredoc text: cd $D\nEOF\nD=; cd $D",
    ];
    for shell in shells() {
        for case in cases {
            let script = format!("{case}\nrc=$?; pwd; exit \"$rc\"");
            let guarded = guard(&script);
            assert_ne!(guarded, script, "unrecognized case: {case}");
            let result = folders.run(shell, &guarded);
            let label = format!("{}: {case}: {result:?}", shell.display());
            assert_eq!(result.status.code(), Some(1), "{label}");
            assert_eq!(result.stderr, folders.diagnostic().as_bytes(), "{label}");
            let prefix = if case.starts_with("cat") {
                "heredoc text: cd $D\n"
            } else {
                ""
            };
            assert_eq!(
                result.stdout,
                format!("{prefix}{}\n", folders.work.display()).as_bytes(),
                "{label}"
            );
        }
    }
}

#[test]
fn empty_cd_leaves_ordinary_shell_semantics_in_place() {
    let folders = Folders::new();
    for shell in shells() {
        let script = "set -e; D=; cd $D; printf 'unexpected success'";
        let result = folders.run(shell, &guard(script));
        assert_eq!(result.status.code(), Some(1), "{shell:?}: {result:?}");
        assert_eq!(result.stderr, folders.diagnostic().as_bytes());
        assert!(result.stdout.is_empty());

        for script in [
            "CDPATH=$HOME; D=somewhere; cd -P $D; pwd; cd -; pwd",
            "D=.; cd $D; pwd; cd -- -P 2>/dev/null; echo $?",
            "D=.; cd $D; D=; cd \"$D\"; rc=$?; pwd; exit \"$rc\"",
            "D=.; cd $D; D=; cd '-invalid-option' $D 2>/dev/null; echo $?",
            "D=.; cd $D && /bin/sh -c 'cd; pwd'",
        ] {
            let guarded = guard(script);
            assert_ne!(guarded, script);
            let native = folders.run(shell, script);
            let actual = folders.run(shell, &guarded);
            assert_eq!(actual.status, native.status, "{shell:?}: {script}");
            assert_eq!(actual.stdout, native.stdout, "{shell:?}: {script}");
            assert_eq!(actual.stderr, native.stderr, "{shell:?}: {script}");
        }

        let script = "D=; cd $D || :\nset -u\n: \"$AFT_CD_UNSET\"";
        let native = folders.run(shell, script);
        let actual = folders.run(shell, &guard(script));
        assert!(!native.status.success());
        assert_eq!(actual.status, native.status);
        assert_eq!(
            actual.stderr,
            [folders.diagnostic().as_bytes(), &native.stderr].concat(),
            "{shell:?}: prepending the guard must not move shell line numbers"
        );
    }
}

#[test]
fn empty_cd_guard_leaves_non_candidates_and_mixed_commands_byte_for_byte() {
    let folders = Folders::new();
    for script in [
        "pwd # cd $D",
        "printf '%s\\n' 'cd $D'",
        "cat <<'EOF'\ncd $D\nEOF\n",
        "cd",
        "cd ~",
        "cd \"$HOME\"",
        "cd -",
        "D=; cd \"$D\"",
        "D=; cd $D; cd",
        "D=; cd -P; cd $D",
        "D=; c\"d\"; cd $D",
        "cd () { printf 'custom cd'; }; D=; cd $D",
    ] {
        assert!(
            matches!(guard(script), Cow::Borrowed(s) if s == script),
            "{script}"
        );
    }
    for shell in shells() {
        for script in [
            "cd; pwd",
            "cd ~; pwd",
            "cd \"$HOME\"; pwd",
            "D=; cd; cd $D; pwd",
        ] {
            let result = folders.run(shell, &guard(script));
            assert!(result.status.success(), "{shell:?}: {script}: {result:?}");
            assert!(result.stderr.is_empty());
            assert_eq!(
                result.stdout,
                format!("{}\n", folders.home.display()).as_bytes()
            );
        }
    }
}
