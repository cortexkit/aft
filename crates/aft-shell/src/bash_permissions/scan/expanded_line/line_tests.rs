//! Lines whose written-out form must not miss a path that the shell uses.

use super::*;
use std::os::unix::fs::symlink;

/// A folder with files and links, all empty.
struct Project {
    _dir: tempfile::TempDir,
    root: PathBuf,
}

impl Project {
    fn new(names: &[&str]) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        for name in names {
            let path = root.join(name);
            if name.ends_with('/') {
                std::fs::create_dir_all(path).unwrap();
            } else {
                std::fs::create_dir_all(path.parent().unwrap()).unwrap();
                std::fs::write(path, "").unwrap();
            }
        }
        Self { _dir: dir, root }
    }

    fn link(&self, target: &str, name: &str) {
        symlink(self.root.join(target), self.root.join(name)).unwrap();
    }

    fn written(&self, line: &str, syntax: ShellSyntax) -> String {
        written_out(line, &self.root, syntax, false)
            .unwrap()
            .map_or_else(|| line.into(), |(line, _)| line)
    }

    /// Each line stays as written, so it keeps its question.
    fn stay(&self, lines: &[&str]) {
        for line in lines {
            assert_eq!(self.written(line, ShellSyntax::Bash), *line);
        }
    }

    fn gives(&self, lines: &[(&str, &str)]) {
        for (line, expected) in lines {
            assert_eq!(self.written(line, ShellSyntax::Bash), *expected, "{line}");
        }
    }
}

#[test]
fn a_command_that_depends_on_itself_in_a_pipeline_is_not_known() {
    let project = Project::new(&["a.md", "sub/x.md", "d/y.md"]);
    project.stay(&[
        "(cd sub; touch a) | cat; cat *.md",
        "(cd sub && mkdir -p a && cp *.md a/) | cat",
        "cat a.md | (cd sub; mkdir x; cat *)",
        "(cd d; touch b) | (cd sub; touch a; cat *)",
    ]);
}

/// `$HOME{a,b}` is `$HOMEa $HOMEb`: braces come before variables.
#[test]
fn braces_are_spread_before_variables_are_read() {
    let project = Project::new(&["link", "a", "b"]);
    project.stay(&[
        "cat link$HOME{_a,_b}",
        "cp link$HOME{1..2} a",
        "cat {$HOME,b}x",
        "for f in a b; do cat link$f{x,y}; done",
        "for f in a b; do cat {$f,b}x; done",
        "for f in a b; do cat a > {$f,b}; done",
    ]);
    let home = std::env::var("HOME").unwrap();
    let home = home.trim_end_matches('/');
    project.gives(&[
        (
            "for f in a b; do cp $f{,.bak}; done",
            "{ cp 'a' 'a'.bak; cp 'b' 'b'.bak; }",
        ),
        (
            "for f in a b; do cat ${f}{x,y}; done",
            "{ cat ax ay; cat bx by; }",
        ),
        (
            "for f in a; do cat \"$f\"{x,y}; done",
            "{ cat \"a\"x \"a\"y; }",
        ),
        ("cat ${HOME}{x,y}", &format!("cat {home}x {home}y")),
        ("cat {$HOME,x}/b", &format!("cat {home}/b x/b")),
    ]);
}

/// Every level of braces takes a level of the stack.
#[test]
fn a_line_with_too_many_braces_in_a_word_is_unreadable() {
    let project = Project::new(&["a"]);
    for word in [
        "{}".repeat(5_000),
        "{a,".repeat(5_000) + "b" + &"}".repeat(5_000),
        format!("{{{}}}", vec!["{1..4000}"; 1_000].join(",")),
    ] {
        for line in [format!("cat {word}"), format!("for f in {word}; do cat a; done")] {
            let (asks, _) = super::super::capture_omitted_targets(|| {
                super::super::scan_with_syntax(
                    &line,
                    &project.root,
                    &project.root,
                    None,
                    ShellSyntax::Bash,
                )
            });
            assert!(asks.iter().any(|ask| ask.unreadable), "{} bytes", line.len());
        }
        assert!(possible_paths(&format!("{word}*"), Some(&project.root)).is_empty());
    }
    project.gives(&[(&format!("cat {}", "{}".repeat(50)), &format!("cat '{}'", "{}".repeat(50)))]);
}

#[test]
fn a_tilde_beside_quotes_is_a_file_name() {
    let project = Project::new(&["~/key"]);
    project.gives(&[
        ("cp \"\"~/key a", "cp '~/key' a"),
        ("cp ''~/* a", "cp '~/key' a"),
        ("cp ~\"\"/key a", "cp '~/key' a"),
        ("cp ~'' a", "cp '~' a"),
        ("cp {\"\",a}~/key b", "cp '~/key' 'a~/key' b"),
    ]);
}
