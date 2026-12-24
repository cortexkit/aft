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
        for line in [
            format!("cat {word}"),
            format!("for f in {word}; do cat a; done"),
        ] {
            let (asks, _) = super::super::capture_omitted_targets(|| {
                super::super::scan_with_syntax(
                    &line,
                    &project.root,
                    &project.root,
                    None,
                    ShellSyntax::Bash,
                )
            });
            assert!(
                asks.iter().any(|ask| ask.unreadable),
                "{} bytes",
                line.len()
            );
        }
        assert!(possible(&project, "", &format!("{word}*")).len() < 3);
    }
    project.gives(&[(
        &format!("cat {}", "{}".repeat(50)),
        &format!("cat '{}'", "{}".repeat(50)),
    )]);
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

/// What the words `raw` of any program may stand for in the line `before; …`.
fn possible(project: &Project, before: &str, raw: &str) -> Vec<String> {
    let line = format!("{before}strings {raw}");
    let values =
        parse_tree(&line).map_or_else(Values::default, |tree| Values::of(tree.root_node(), &line));
    possible_paths(raw, Some(&project.root), &values)
}

#[test]
fn anything_may_stand_for_an_unknown_part_of_a_word_with_a_wildcard() {
    let project = Project::new(&["key.md", "sub/key", "sub/.hid", "x"]);
    for (before, raw, expected) in [
        ("", "*$X", &["key.md", "sub", "x"][..]),
        ("", "k*$X", &[".", "key.md"]),
        ("", "\"$X\"k*", &["key.md"]),
        ("", "key$X*", &[".", "key.md"]),
        ("", "s*/$X*", &[".", "sub/.hid", "sub/key"]),
        ("", "sub/k*$(date)", &["sub/", "sub/key"]),
        ("", "sub/k*`date`", &["sub/", "sub/key"]),
        ("", "sub/k*\"$@\"", &["sub/", "sub/key"]),
        ("", "sub/$X/k*", &["sub/"]),
        ("", "$X/k*", &["sub/key"]),
        ("", "k*$'\\x2emd'", &["key.md"]),
        ("", "k*$''", &["key.md"]),
        ("", "k*{,.x}", &["key.md"]),
        ("", "{k*,}", &["key.md"]),
        ("", "{01..3}k*", &["key.md"]),
        ("", "key.m{$X,d}", &[".", "key.md"]),
        // Without a wildcard or braces the card shows the word.
        ("", "key$X", &[]),
        ("", "\"k*$X\"", &[]),
        ("X=sub; ", "$X/k*", &["sub/key"]),
        ("X=sub && ", "${X}/k*", &["sub/key"]),
        ("X=sub/key; ", "$X*", &["sub/key"]),
        ("X=\"$HOME/none\"; ", "$X/k*", &[]),
        ("HOME=sub; ", "~/k*", &["sub/key"]),
        ("X=sub; X=x; ", "$X/k*", &["sub/key"]),
        ("[ -e a ] && X=sub; ", "$X/k*", &["sub/key"]),
        ("read X; X=sub; ", "./$X/k*", &["./", "./sub/key"]),
    ] {
        assert_eq!(possible(&project, before, raw), expected, "{before}{raw}");
    }
}

#[test]
fn a_cd_whose_redirect_may_fail_leaves_the_folder_unknown() {
    let project = Project::new(&["a.md", "sub/x.md"]);
    project.stay(&[
        "cd sub < missing; cat *",
        "cd sub 2>&9; cat *",
        "< missing cd sub; cat *",
        "{ cd sub; } < missing; cat *",
    ]);
    project.gives(&[(
        "cd sub 2>/dev/null && cat *",
        "cd sub 2>/dev/null && cat x.md",
    )]);
}

#[test]
fn a_link_below_a_moved_folder_may_lead_elsewhere() {
    let project = Project::new(&["d1/", "d2/", "one/a", "two/b"]);
    project.link("one", "d1/l");
    project.link("two", "d2/l");
    project.stay(&[
        "mv d1 d3; mv d2 d1; cat d1/l/*",
        "mv d1 d3; mv d2 d1; cat d*/l/*",
        "rm -r d1; mv d2 d1; cp d1/l/* .",
        "mv d1 d3; mv d2 d1; cd d1/l; cat *",
        "mv d1 d3; mv d2 d1; for f in d1/l/*; do cat $f; done",
        "mv d1 d3; mv d2 d1; find d1/l/ -type f -exec cat '{}' ';'",
    ]);
    project.gives(&[("mv one d3; cat d2/l/*", "mv one d3; cat d2/l/b")]);
}

#[test]
fn names_after_a_dash_count_as_changed() {
    let project = Project::new(&["a.md", "sub/x.md"]);
    project.stay(&[
        "mv --target-directory=sub a.md; cat sub/*",
        "mv --t=sub a.md; cat sub/*",
        "mv -tsub a.md; cat sub/*",
        "touch -- -n.md; cat *.md",
        "mkdir -- -n; ls -d *",
    ]);
}

#[test]
fn a_redirect_may_give_a_variable_a_value() {
    let project = Project::new(&["a"]);
    project.stay(&[
        ": {HOME}>log; cat \"$HOME\"/x",
        ": {PWD}<a; cat \"$PWD\"/x",
        "for f in a b; do : {f}>log; cat $f; done",
    ]);
}

#[test]
fn a_file_that_a_redirect_makes_counts_where_it_is_made() {
    let project = Project::new(&["a.md", "sub/x.md", "other/y.md"]);
    project.link("other/new.md", "dangling");
    project.stay(&[
        "echo > n.md; cd sub; cat ../*.md",
        "(cd sub; echo > n.md); cat sub/*.md",
        "for f in *; do cat $f; done > n.md",
        "echo > dangling; cat other/*",
        "touch dangling; cat other/*",
        "cp a.md dangling; cat other/*",
    ]);
    project.gives(&[("cat *.md > n.md", "cat a.md > n.md")]);
}

#[test]
fn find_also_comes_to_what_its_own_command_adds() {
    let project = Project::new(&["a.md", "sub/x.md", "out/"]);
    project.stay(&[
        "find '.' -name '*.md' -exec cp '{}' sub/ ';'",
        "find '.' -name x.md -exec mv '{}' out ';'",
        "find sub -name x.md -exec cp '{}' '{}.md' ';'",
        // The last file is where the others go, and the order isn't known.
        "find sub -exec cp '{}' +",
        "find sub -type f -exec grep '{}' +",
    ]);
    project.gives(&[
        (
            "find sub -name x.md -exec cp {} out ';'",
            "{ find sub -name x.md; cp sub/x.md out; }",
        ),
        (
            "find sub -name x.md -exec cp -t out {} +",
            "{ find sub -name x.md; cp -t out sub/x.md; }",
        ),
        (
            "find sub -name x.md -exec grep a {} +",
            "{ find sub -name x.md; grep a sub/x.md; }",
        ),
    ]);
}

#[test]
fn time_may_change_the_folder() {
    let project = Project::new(&["a", "sub/a"]);
    project.stay(&["time cd sub; cat \"$PWD\"/a", "time cd sub; cat a*"]);
}

/// In `a -t z` the shell writes to `z`, in `-t a z` to `a`. The language
/// settings decide which of them it makes of `*`.
#[test]
fn an_option_among_the_names_of_a_wildcard_keeps_the_word() {
    let project = Project::new(&["a", "-t", "z/"]);
    project.stay(&["cp * out", "head *"]);
    project.gives(&[("cp ./* out", "cp ./-t ./a ./z out")]);
}

#[test]
fn a_set_with_a_caret_stays_in_sh() {
    let project = Project::new(&["a.md", "b.md"]);
    let line = "cat [^a].md";
    assert_eq!(project.written(line, ShellSyntax::Posix), line);
    assert_eq!(project.written(line, ShellSyntax::Bash), "cat b.md");
}

#[cfg(target_os = "macos")]
#[test]
fn two_spellings_of_a_name_are_one_on_a_mac() {
    let project = Project::new(&["a.md", "sub/x.md", "e\u{301}.md"]);
    project.stay(&[
        "mv a.md SUB; cat sub/*",
        "mkdir NEW; cp a.md NEW/; cat new/*",
        "cat \u{e9}*",
        "cat ?.md",
    ]);
}

#[test]
fn a_word_that_the_grammar_leaves_a_dollar_out_of_stays() {
    let project = Project::new(&["a"]);
    project.stay(&["cp $\"\"\\\\a} b", "cat $\"\"[a]"]);
}
