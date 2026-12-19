use super::*;

#[test]
fn path_follows_bash_search_without_using_the_daemon_path() {
    let mut f = Fixture::new();
    f.exe("prog");
    f.exe("bin/prog");
    f.exe("also/prog");
    fs::create_dir_all(f.path("dirhit/prog")).unwrap();
    fs::create_dir(f.path("notexec")).unwrap();
    fs::write(f.path("notexec/prog"), b"not executable").unwrap();

    for path in ["", ":bin", ".:bin"] {
        f.env.insert("PATH".into(), path.into());
        f.programs("prog", &["prog"]);
    }
    f.env
        .insert("PATH".into(), "dirhit:notexec:bin:also".into());
    f.programs("prog; @/bin/prog", &["bin/prog"]);
    f.env.insert("PATH".into(), "also:bin".into());
    f.programs("prog", &["also/prog"]);
    f.env.remove(OsStr::new("PATH"));
    f.refuses(&[("prog", NotProvable::UnresolvedProgram)]);
    f.programs("@/bin/prog", &["bin/prog"]);
}

#[test]
fn cd_branches_keep_starting_folder_and_pin_one_file_per_bare_name() {
    let mut f = Fixture::new();
    f.exe("tools/prog");
    f.exe("a/tools/prog");
    f.exe("b/tools/prog");
    f.env.insert("PATH".into(), "tools".into());
    f.refuses(&[
        ("cd a || cd b; prog", NotProvable::AmbiguousPath),
        ("prog; cd a; prog", NotProvable::AmbiguousPath),
        ("prog; cd a && prog", NotProvable::AmbiguousPath),
    ]);
    f.programs("cd a && prog", &["a/tools/prog"]);
    f.programs("cd a || prog", &["tools/prog"]);
    f.programs("cd a | prog; prog", &["tools/prog"]);
    f.programs("cd '' && prog", &["tools/prog"]);
    let b = f.path("b/tools/prog");
    fs::remove_file(&b).unwrap();
    symlink(f.path("a/tools/prog"), b).unwrap();
    f.refuses(&[("cd a || cd b; prog", NotProvable::AmbiguousPath)]);
    let start = f.path("tools/prog");
    fs::remove_file(&start).unwrap();
    symlink(f.path("a/tools/prog"), start).unwrap();
    f.programs("cd a || cd b; prog", &["a/tools/prog"]);
    f.refuses(&[("cd missing; prog", NotProvable::WorkingFolder)]);
}

#[test]
fn every_spelling_and_the_launch_shell_reach_the_policy() {
    use NotProvable::ProgramPolicy;
    use ProgramRefusal::{AgentWritable, PinOrTaskImage};
    let f = Fixture::new();
    f.add_tools(&["prog"]);
    // A second spelling that keeps the file's own name.
    fs::create_dir(f.path("alias")).unwrap();
    symlink(f.path("bin/prog"), f.path("alias/prog")).unwrap();
    let mut checked = Vec::new();
    let analysis = f
        .check("prog; @/alias/prog", |spelling, canonical| {
            checked.push((spelling.to_owned(), canonical.to_owned()));
            Ok(())
        })
        .unwrap();
    assert_eq!(analysis.programs, BTreeSet::from([f.canonical("bin/prog")]));
    assert_eq!(
        checked,
        [
            (f.path("bin/bash"), f.canonical("bin/bash")),
            (f.path("bin/prog"), f.canonical("bin/prog")),
            (f.path("alias/prog"), f.canonical("bin/prog")),
        ]
    );
    assert_eq!(
        f.check("prog; @/alias/prog", |spelling, _| {
            if spelling.ends_with("alias/prog") {
                Err(AgentWritable)
            } else {
                Ok(())
            }
        }),
        Err(ProgramPolicy(AgentWritable))
    );
    assert_eq!(
        f.check("prog", |_, canonical| {
            if canonical.ends_with("bash") {
                Err(AgentWritable)
            } else {
                Ok(())
            }
        }),
        Err(ProgramPolicy(AgentWritable))
    );

    f.exe("task-image/gh");
    symlink(f.path("task-image/gh"), f.path("bin/gh")).unwrap();
    assert_eq!(
        f.check("gh", |_, canonical| {
            if canonical.ends_with("task-image/gh") {
                Err(PinOrTaskImage)
            } else {
                Ok(())
            }
        }),
        Err(ProgramPolicy(PinOrTaskImage))
    );
}

#[test]
fn exact_bash_pin_prefix_quotes_each_canonical_name() {
    let f = Fixture::new();
    let relative = "real space'/line\nbreak/prog+one";
    f.exe(relative);
    symlink(f.path(relative), f.path("bin/prog+one")).unwrap();
    let prefix = f.analyze("prog+one; prog+one").unwrap().pin_prefix;
    let root = f.root.path().canonicalize().unwrap();
    assert_eq!(
        prefix,
        format!(
            concat!(
                "builtin set +o posix && builtin shopt -u checkhash || exit 126\n",
                "builtin hash -p '{}/real space'\\''/line\nbreak/prog+one' 'prog+one' || exit 126\n",
            ),
            root.display()
        )
    );
    for (shell, path) in [
        (BashShell::Powershell, "bin/bash"),
        (BashShell::Bash, "bin/prog+one"),
        (BashShell::Bash, "missing/bash"),
    ] {
        assert_eq!(
            analyze(
                "prog+one",
                shell,
                &f.path(path),
                f.root.path(),
                &f.env,
                |_, _| Ok(())
            ),
            Err(NotProvable::LaunchShell)
        );
    }
}

#[test]
fn rejects_unrepresentable_programs_and_refuses_instead_of_truncating() {
    let f = Fixture::new();
    // Test the representation boundary independent of the filesystem's own
    // maximum path length and filename encoding rules.
    let path_check = super::super::resolve::representable_path;
    let non_utf8 = OsString::from_vec(vec![b'/', 0xff]);
    assert_eq!(
        path_check(Path::new(&non_utf8)),
        Err(NotProvable::ProgramPath)
    );
    assert_eq!(
        path_check(Path::new(&format!("/{}", "x".repeat(1023)))),
        Ok(())
    );
    assert_eq!(
        path_check(Path::new(&format!("/{}", "x".repeat(1024)))),
        Err(NotProvable::ProgramPath)
    );

    let mut names = Vec::new();
    for i in 0..33 {
        let name = format!("p{i}");
        f.exe(format!("bin/{name}"));
        names.push(name);
    }
    assert_eq!(
        f.analyze(&names[..32].join("; ")).unwrap().programs.len(),
        32
    );
    f.refuses(&[(&names.join("; "), NotProvable::TooManyPrograms)]);
}
