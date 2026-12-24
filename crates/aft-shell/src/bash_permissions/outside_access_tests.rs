//! The access each outside path in a line needs: working folders, link
//! sources, option values and redirects through in-project links.

use std::path::{Path, PathBuf};

use super::indirect::ShellSyntax;
use super::scan::scan_with_syntax;
use crate::access_policy::AccessOperation::{self, Read, Write};

/// Every outside target of `command`, run from `cwd` in `project`.
fn targets(command: &str, project: &Path, cwd: &Path) -> Vec<(PathBuf, AccessOperation)> {
    scan_with_syntax(command, project, cwd, None, ShellSyntax::Bash)
        .into_iter()
        .flat_map(|ask| ask.targets)
        .map(|target| (target.path, target.operation))
        .collect()
}

// `/usr` is outside every test project and outside the system temp folder,
// which the scanner never asks about.
fn outside() -> PathBuf {
    Path::new("/usr").canonicalize().unwrap()
}

#[test]
fn unreadable_sed_keeps_a_literal_output_for_refusal() {
    assert_unreadable_target("sed -n 'w /usr/aft-out\ne :' f", "aft-out");
}

#[test]
fn unreadable_rsync_keeps_a_literal_temp_dir_for_refusal() {
    assert_unreadable_target(r#"rsync --temp-dir /usr/aft-tmp f "$PWD/dest/""#, "aft-tmp");
}

#[test]
fn unreadable_scan_reuses_operand_and_redirect_readers() {
    assert_unreadable_target("sed -n 'e :' f; touch /usr/aft-out", "aft-out");
    assert_unreadable_target("sed -n 'e :' f > /usr/aft-out", "aft-out");
}

#[test]
fn unreadable_nested_scan_keeps_the_literal_target_for_refusal() {
    let project = tempfile::tempdir().unwrap();
    let command = "bash -c 'sed -n \"e :\" f > /usr/aft-out'";
    let asks = scan_with_syntax(
        command,
        project.path(),
        project.path(),
        None,
        ShellSyntax::Bash,
    );
    let unreadable = asks
        .iter()
        .find(|ask| ask.unreadable)
        .expect("nested scan is unreadable");
    assert_eq!(unreadable.targets.len(), 1, "{asks:?}");
    assert_eq!(unreadable.targets[0].path, outside().join("aft-out"));
}

#[test]
fn unreadable_scan_does_not_infer_paths_from_expansions_or_non_path_arguments() {
    let project = tempfile::tempdir().unwrap();
    for command in [
        "sed -n 'e :' f; printf '%s' /usr/aft-out",
        "sed -n 'e :' f; touch ../aft-out",
        r#"sed -n 'e :' f > "$PWD/../aft-out""#,
        "sed -n 'e :' f > /usr/aft-*",
        "sed -n 'e :' f > /usr/aft-out; echo 'unclosed",
    ] {
        let asks = scan_with_syntax(
            command,
            project.path(),
            project.path(),
            None,
            ShellSyntax::Bash,
        );
        let [ask] = asks.as_slice() else {
            panic!("expected one unreadable Bash ask for {command}: {asks:?}");
        };
        assert!(
            ask.unreadable && ask.targets.is_empty(),
            "{command}: {asks:?}"
        );
    }
}

fn assert_unreadable_target(command: &str, suffix: &str) {
    let project = tempfile::tempdir().unwrap();
    let asks = scan_with_syntax(
        command,
        project.path(),
        project.path(),
        None,
        ShellSyntax::Bash,
    );
    let [ask] = asks.as_slice() else {
        panic!("expected one unreadable Bash ask, got {asks:?}");
    };
    assert!(ask.unreadable, "{asks:?}");
    let [target] = ask.targets.as_slice() else {
        panic!("expected one known outside target, got {asks:?}");
    };
    assert_eq!(target.path, outside().join(suffix));
    assert_eq!(target.operation, Write);
}

#[test]
fn an_outside_working_folder_is_written_unless_every_command_only_reads() {
    let project = tempfile::tempdir().unwrap();
    let usr = outside();
    for (command, operation) in [
        ("cd /usr && git clean -fq", Write),
        ("cd /usr && git checkout -- f", Write),
        ("cd /usr && make -s", Write),
        ("cd /usr && sed -i s/o/X/ f", Write),
        ("cd /usr && tar -xf t.tar", Write),
        ("cd /usr && find . -name u -delete", Write),
        ("cd /usr && find . -exec rm {} +", Write),
        ("cd /usr && git branch -D old", Write),
        ("cd /usr && git diff --output=patch", Write),
        ("cd /usr && file -C -m magic", Write),
        ("cd /usr && ./cat f", Write),
        ("cd /usr && cat f | xargs rm", Write),
        ("x > >(cd /usr && tee w)", Write),
        // A later command may still run in the outside folder: the first
        // `cd` can succeed and skip the second, and functions and assignments
        // can change what a reader's name runs.
        ("cd /usr || cd .; make", Write),
        ("cd /usr && ls; cd - && make", Write),
        ("cat() { make; }; cd /usr && cat f", Write),
        ("PATH=.; cd /usr && ls", Write),
        ("cd /usr && ls -la", Read),
        ("cd /usr && cat f | grep -n x | head -5", Read),
        ("cd /usr && cat f && > w", Write),
        ("cd /usr && cat f; > w", Write),
        ("cd /usr && > w && cat f", Write),
        ("cd /usr && cat f && < input", Read),
        ("cd /usr && cat f 2>&1", Read),
        ("cd /usr && cat f > /dev/null", Read),
        ("cd /usr && cat f && > /usr/aft-absolute-redirect", Read),
        ("cd /usr && find . -name '*.h' | wc -l", Read),
        ("cd /usr && [[ -d lib ]] && stat lib", Read),
        ("cd /usr && sed -n '1,12p' f | sort -u", Read),
        ("cd /usr && sed -n -E -e '/^## 1/,/^## 2/p' f", Read),
        ("cd /usr && sed -i '' 16d f", Write),
        ("cd /usr && sed -n 'w out' f", Write),
        ("cd /usr && sort -o out f", Write),
    ] {
        let found = targets(command, project.path(), project.path());
        assert!(
            found.contains(&(usr.clone(), operation)),
            "{command}: {found:?}"
        );
        assert!(
            !found.contains(&(usr.clone(), if operation == Write { Read } else { Write })),
            "{command}: {found:?}"
        );
    }

    for (command, operation) in [("git clean -fq", Write), ("ls && true", Read)] {
        let found = targets(command, project.path(), &usr);
        assert_eq!(found, [(usr.clone(), operation)], "{command}");
    }
    let found = targets("printf x | tee w", project.path(), &usr);
    assert_eq!(found, [(usr.clone(), Write), (usr.join("w"), Write)]);
}

#[test]
fn git_needs_write_access_to_an_outside_repository_even_for_reads() {
    let project = tempfile::tempdir().unwrap();
    let usr = outside();
    // Repository configuration can cause these nominal readers to run code.
    // The classification does not depend on reading the configuration.
    for subcommand in ["status --short", "log -p", "show", "diff --stat", "blame f"] {
        let line = format!("cd /usr && git {subcommand}");
        let found = targets(&line, project.path(), project.path());
        assert!(found.contains(&(usr.clone(), Write)), "{line}: {found:?}");
    }
    assert_eq!(
        targets("git log -1", project.path(), &usr),
        [(usr.clone(), Write)]
    );
    let found = targets(r#"git "--git-dir=$PWD/lib" diff"#, project.path(), &usr);
    assert!(found.contains(&(usr.join("lib"), Write)), "{found:?}");
    for (line, path) in [
        ("git -C /usr -C lib status", usr.join("lib")),
        ("git -C /usr -C '' status", usr.clone()),
        ("git -C /usr --git-dir lib log -1", usr.join("lib")),
        ("git --git-dir=lib -C /usr log -1", usr.join("lib")),
        ("git --git-dir '/usr' diff", usr.clone()),
        ("git > /dev/null --git-dir='/usr' show", usr.clone()),
        ("git --work-tree /usr status", usr.clone()),
        ("git --work-tree=/usr status", usr.clone()),
        ("git -C /usr log --oneline", usr.clone()),
        ("git -C /usr branch --list 'x*'", usr.clone()),
        ("git -C /usr branch -a", usr.clone()),
        ("git -C /usr tag -l 'v*'", usr.clone()),
        ("git -C /usr tag", usr.clone()),
        ("git -C /usr remote -v", usr.clone()),
        ("git -C /usr remote show -n origin", usr.clone()),
        ("git -C /usr remote get-url origin", usr.clone()),
        ("git -C /usr stash list", usr.clone()),
        ("git -C /usr worktree list", usr.clone()),
        ("git -C /usr config --list", usr.clone()),
        ("git -C /usr config --get user.name", usr),
    ] {
        let found = targets(line, project.path(), project.path());
        assert!(found.contains(&(path, Write)), "{line}: {found:?}");
    }
    for line in [
        "git log -1",
        "git -C . --git-dir=.git status",
        "git --work-tree=. diff",
    ] {
        assert!(
            targets(line, project.path(), project.path()).is_empty(),
            "{line}"
        );
    }
}

#[test]
fn tool_folder_options_and_outputs_keep_concrete_write_targets() {
    let project = tempfile::tempdir().unwrap();
    let usr = outside();
    let mut failures = Vec::new();
    for (command, suffix) in [
        ("tar -xf a.tar -C /usr", ""),
        ("tar -cf a.tar -C /usr f", ""),
        ("tar -tf a.tar --directory=/usr", ""),
        ("tar -cf /usr/aft-out.tar f", "aft-out.tar"),
        ("git clone -q . /usr/aft-out", "aft-out"),
        ("git init /usr/aft-out", "aft-out"),
        ("git worktree add /usr/aft-out", "aft-out"),
        ("git diff --output=/usr/aft-out", "aft-out"),
        ("make -C /usr", ""),
        ("ninja -C /usr", ""),
        ("unzip a.zip -d /usr", ""),
        ("cmake -S . -B /usr/aft-out", "aft-out"),
        ("cmake -E copy f /usr/aft-out", "aft-out"),
        ("pnpm -C /usr install", ""),
        ("yarn --cwd /usr install", ""),
        ("bun build f.ts --outdir /usr/aft-out", "aft-out"),
        ("cargo build --target-dir /usr/aft-out", "aft-out"),
        ("go build -o /usr/aft-out .", "aft-out"),
        ("pip install -t /usr/aft-out x", "aft-out"),
        ("python3 -m venv /usr/aft-out", "aft-out"),
        ("rsync f /usr/aft-out", "aft-out"),
        ("zip /usr/aft-out.zip f", "aft-out.zip"),
        ("7z a /usr/aft-out.7z f", "aft-out.7z"),
        ("curl -o /usr/aft-out https://example.com/f", "aft-out"),
        ("printf x | tee /usr/aft-out", "aft-out"),
        ("cc f.c -o /usr/aft-out", "aft-out"),
    ] {
        let found = targets(command, project.path(), project.path());
        let path = usr.join(suffix);
        if !found.contains(&(path.clone(), Write)) || found.contains(&(path, Read)) {
            failures.push(format!("{command}: {found:?}"));
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

#[test]
fn link_sources_are_written_through_the_new_link() {
    let project = tempfile::tempdir().unwrap();
    let project_path = project.path().canonicalize().unwrap();
    let source = PathBuf::from("/usr/aft-in");
    for (command, operation) in [
        ("ln /usr/aft-in h", Write),
        ("ln -P /usr/aft-in h", Write),
        ("link /usr/aft-in h", Write),
        ("cp -l /usr/aft-in h", Write),
        ("cp -al /usr/aft-in h", Write),
        ("cp --link /usr/aft-in h", Write),
        ("cp -s /usr/aft-in s", Write),
        ("cp --symbolic /usr/aft-in s", Write),
        ("cp /usr/aft-in got", Read),
        ("cp -a /usr/aft-in got", Read),
        ("install /usr/aft-in got", Read),
    ] {
        let found = targets(command, &project_path, &project_path);
        assert_eq!(found, [(source.clone(), operation)], "{command}");
    }
    // A symlink stores text; the outside path is checked when the link
    // is used. A hard-linked inode loses that path identity at creation.
    for command in ["ln -s /usr/aft-in s", "ln -s /usr/aft-in"] {
        assert!(targets(command, &project_path, &project_path).is_empty());
    }
    let relative = source.strip_prefix("/").unwrap();
    let prefix = "../".repeat(project_path.components().count() - 1);
    let relative = format!("{prefix}{}", relative.display());
    for head in ["ln", "link", "cp -l"] {
        let command = format!("{head} {relative} hard-link");
        assert_eq!(
            targets(&command, &project_path, &project_path),
            [(source.clone(), Write)]
        );
    }

    // Copying an in-project link without following it makes another link to
    // the outside file.
    let lib = outside().join("lib");
    std::os::unix::fs::symlink(&lib, project_path.join("lnk")).unwrap();
    for (command, operation) in [
        ("cp -P lnk c", Write),
        ("cp -d lnk c", Write),
        ("cp -a lnk c", Write),
        ("cp -R lnk c", Write),
        ("cp --no-dereference lnk c", Write),
        ("cp lnk c", Read),
    ] {
        let found = targets(command, &project_path, &project_path);
        assert_eq!(found, [(lib.clone(), operation)], "{command}");
    }
}

#[test]
fn values_of_options_after_the_operands_are_not_destinations() {
    let project = tempfile::tempdir().unwrap();
    for command in [
        "cp rc /usr/aft-out --sparse always",
        "cp rc /usr/aft-out --no-preserve mode",
        "cp --sparse always rc /usr/aft-out",
        "cp rc --no-preserve mode /usr/aft-out",
    ] {
        let found = targets(command, project.path(), project.path());
        assert_eq!(found, [(PathBuf::from("/usr/aft-out"), Write)], "{command}");
    }
}

#[test]
fn option_words_after_an_operand_are_operands_to_bsd_tools() {
    let project = tempfile::tempdir().unwrap();
    for command in [
        "cp rc -S /usr/aft-out",
        "cp rc --suffix /usr/aft-out",
        "cp rc --group /usr/aft-out",
        "mv rc -S /usr/aft-out",
        "mv rc -bS /usr/aft-out",
        "mv rc --mode /usr/aft-out",
        "ln rc -S /usr/aft-out",
        "install rc -m /usr/aft-out",
        "ln -s rc --suffix /usr/aft-out",
    ] {
        let found = targets(command, project.path(), project.path());
        assert_eq!(found, [(PathBuf::from("/usr/aft-out"), Write)], "{command}");
    }
    // GNU reads a trailing option as an option; the source is still only read.
    let found = targets("cp /usr/aft-in . -v", project.path(), project.path());
    assert_eq!(found, [(PathBuf::from("/usr/aft-in"), Read)]);
}

#[test]
fn a_new_file_below_an_in_project_link_is_written_where_the_link_leads() {
    let project = tempfile::tempdir().unwrap();
    let project_path = project.path().canonicalize().unwrap();
    let usr = outside();
    std::os::unix::fs::symlink(&usr, project_path.join("lnk")).unwrap();
    for command in ["x > lnk/aft-new-file", "touch lnk/aft-new-file"] {
        let found = targets(command, &project_path, &project_path);
        assert_eq!(found, [(usr.join("aft-new-file"), Write)], "{command}");
    }
}

/// Every ask of `command`, run from `cwd` in `project`.
fn asks(command: &str, project: &Path, cwd: &Path) -> Vec<super::PermissionAsk> {
    scan_with_syntax(command, project, cwd, None, ShellSyntax::Bash)
}

#[test]
fn a_reader_with_an_option_off_its_list_or_not_spelled_plainly_writes() {
    let project = tempfile::tempdir().unwrap();
    let usr = outside();
    for command in [
        // Escapes, abbreviations, empty expansions, ANSI-C quoting and
        // command substitutions hide a writing option from a spelling check.
        r"find . -name u -\fprint w",
        r"find . -name u -\delete",
        "find . -name u ${x}-delete",
        "find . -name u $(printf -- -delete)",
        r"sort --outpu\t=w f",
        "sort --out=w f",
        "sort ${x}-o w f",
        "sort -'o' w f",
        "sort \"-o\" w f",
        "sort $(printf -- --output=w) f",
        r"sed -n $'1\x77 o' f",
        r"sed -\i s/o/X/ f",
        "sed ${x}-i s/o/X/ f",
        // `-l` takes a value in GNU sed only, which moves the script.
        "sed -n -l 5 '1w o' f",
        r"git log --outpu\t=w",
        "git diff ${x}--output=w",
        "git show --out=w",
        "file --comp -m m",
        r"file --compil\e -m m",
        // The program word must be plain too.
        r"\cat f",
        r"ca\t f",
        "${x}cat f",
        "\"cat\" f",
        // A word that may expand to an option can't be checked.
        "cat \"$f\"",
        "cat $f",
        "ls *",
        "printf -v PATH .",
        "test -v x",
        "diff -l a b",
    ] {
        let line = format!("cd /usr && {command}");
        let line_asks = asks(&line, project.path(), project.path());
        let found: Vec<_> = line_asks
            .iter()
            .flat_map(|ask| &ask.targets)
            .map(|target| (target.path.clone(), target.operation))
            .collect();
        assert!(
            found.contains(&(usr.clone(), Write)) || line_asks.iter().any(|ask| ask.unreadable),
            "{line}: {line_asks:?}"
        );
    }
}

#[test]
fn common_read_only_options_keep_the_outside_folder_a_read() {
    let project = tempfile::tempdir().unwrap();
    let usr = outside();
    for command in [
        "ls -la",
        "ls -1d lib",
        "ls --color=auto -lh",
        "head -20 f",
        "head -n 5 f",
        "tail -n +5 f",
        "tail -1 f",
        "grep -rn --include='*.rs' foo .",
        "grep -A3 -e '-x' f",
        "grep -c \"a b\" f",
        "grep -n '' f",
        "cut -d' ' -f1 f",
        "cut -c1-12 f",
        "sort -k2,2 -t, f",
        "sort -u f",
        "diff -u a b",
        "diff <(sort a) <(sort b)",
        "sed -n \"1,5p\" f",
        "sed -n -e 1p -- f",
        "wc -l f",
        "stat -f %z f",
        "du -sh .",
        "shasum -a 256 f",
        "echo \"$x\" ----",
        "cat -- \"$f\"",
        "cat ~/f",
        "find . -name '*.h' -mtime -1 -type f -print",
        "readlink -f f",
        "tr -d x",
        "test -f f",
    ] {
        let line = format!("cd /usr && {command}");
        let found = targets(&line, project.path(), project.path());
        assert!(found.contains(&(usr.clone(), Read)), "{line}: {found:?}");
        assert!(!found.contains(&(usr.clone(), Write)), "{line}: {found:?}");
    }
}

#[test]
fn links_inside_a_tree_copy_are_written_where_they_lead() {
    let project = tempfile::tempdir().unwrap();
    let project_path = project.path().canonicalize().unwrap();
    let lib = outside().join("lib");
    let missing = PathBuf::from("/usr/aft-missing");
    let sub = project_path.join("sub");
    std::fs::create_dir_all(sub.join("deep")).unwrap();
    std::fs::write(sub.join("f"), "").unwrap();
    std::os::unix::fs::symlink(&lib, sub.join("deep/l")).unwrap();
    std::os::unix::fs::symlink("/usr/aft-missing", sub.join("dangle")).unwrap();
    // A link inside the project, and a destination that already holds an
    // outside link: neither is reported.
    std::os::unix::fs::symlink(sub.join("f"), sub.join("inside")).unwrap();
    std::fs::create_dir(project_path.join("dst")).unwrap();
    std::os::unix::fs::symlink(outside().join("share"), project_path.join("dst/s")).unwrap();

    for command in [
        "cp -a sub copy",
        "cp -R sub copy",
        "cp -r sub/ dst",
        "cp --archive sub copy",
        "cp -at dst sub",
        "cp --target-directory=dst -r sub",
        "rsync -a sub copy",
        "rsync -rl sub/ copy",
        "ditto sub copy",
        "tar -cf - sub",
        "tar czf a.tgz sub",
        "tar -C sub -cf - .",
        "tar --directory=sub -cf - deep",
    ] {
        let mut found = targets(command, &project_path, &project_path);
        found.sort_by(|a, b| a.0.cmp(&b.0));
        let mut expected = vec![(lib.clone(), Write), (missing.clone(), Write)];
        if command.ends_with("deep") {
            expected.pop();
        }
        expected.sort_by(|a, b| a.0.cmp(&b.0));
        assert_eq!(found, expected, "{command}");
    }

    for command in [
        "cp sub/f copy",
        "cp -a sub/f copy",
        "rsync -r sub copy",
        "tar -xf a.tar",
        "cp -a f dst",
    ] {
        let found = targets(command, &project_path, &project_path);
        assert_eq!(found, [], "{command}");
    }

    // A glob source is walked from the folder in front of the glob, here the
    // project itself, so the link in `dst` counts as well.
    let mut found = targets("cp -a s?b copy", &project_path, &project_path);
    found.sort_by(|a, b| a.0.cmp(&b.0));
    let mut expected = vec![
        (lib.clone(), Write),
        (missing.clone(), Write),
        (outside().join("share"), Write),
    ];
    expected.sort_by(|a, b| a.0.cmp(&b.0));
    assert_eq!(found, expected);

    // A source outside the project is still only read; a missing one holds
    // no links to walk.
    let found = targets(
        "cp -a /usr/aft-missing-dir got",
        &project_path,
        &project_path,
    );
    assert_eq!(
        found,
        [(PathBuf::from("/usr/aft-missing-dir"), Read)],
        "a missing source holds no links"
    );
}

#[test]
fn relative_links_are_checked_at_their_copied_locations() {
    let workspace = tempfile::tempdir().unwrap();
    let workspace = workspace.path().canonicalize().unwrap();
    let project = workspace.join("project");
    let sub = project.join("nested/sub");
    std::fs::create_dir_all(&sub).unwrap();
    std::fs::write(project.join("victim"), "").unwrap();
    let outside = outside().join("aft-copied-link-victim");
    // Keep the copied link's target outside even when the workspace is under
    // the system temp folder, where the scanner does not ask about writes.
    std::os::unix::fs::symlink(&outside, workspace.join("victim")).unwrap();
    std::os::unix::fs::symlink("../../victim", sub.join("link")).unwrap();
    std::fs::create_dir(project.join("existing")).unwrap();

    for (command, escapes) in [
        ("cp -a nested/sub copy; printf x > copy/link", true),
        ("rsync -a nested/sub new", true),
        ("cp -a nested/sub existing", false),
        ("cp -a nested/sub/. existing", true),
        ("cp -a nested/sub/ existing", true),
        ("cp -aT nested/sub existing", true),
        ("rsync -a nested/sub existing", false),
        ("rsync -a nested/sub/ existing", true),
        ("ditto nested/sub existing", true),
        ("tar -C nested -cf - sub | tar -xf - -C .", true),
        ("tar -C nested -C sub -cf - . | tar -xf - -C existing", true),
    ] {
        let found = targets(command, &project, &project);
        let expected = escapes.then(|| (outside.clone(), Write));
        assert_eq!(found, expected.into_iter().collect::<Vec<_>>(), "{command}");
    }
}

#[test]
fn unknown_copy_destinations_keep_known_link_targets() {
    let project = tempfile::tempdir().unwrap();
    let project = project.path().canonicalize().unwrap();
    let tree = project.join("tree");
    std::fs::create_dir(&tree).unwrap();
    std::os::unix::fs::symlink("../inside", tree.join("relative")).unwrap();
    let absolute = outside().join("aft-absolute-copy-link");
    std::os::unix::fs::symlink(&absolute, tree.join("absolute")).unwrap();

    for command in [
        r#"cp -a tree "$dest""#,
        "tar -C tree -cf a.tar .",
        r#"tar -C tree -cf - . | tar -xf - -C "$dest""#,
    ] {
        let found = asks(command, &project, &project);
        assert!(
            found.iter().any(|ask| ask.unreadable),
            "{command}: {found:?}"
        );
        assert_eq!(
            targets(command, &project, &project),
            [(absolute.clone(), Write)]
        );
    }

    // A link that stays in the archive's tree does not need to be rebased
    // until the extraction folder is known.
    std::fs::remove_file(tree.join("relative")).unwrap();
    std::os::unix::fs::symlink("inside", tree.join("relative")).unwrap();
    let found = asks("tar -C tree -cf a.tar .", &project, &project);
    assert!(!found.iter().any(|ask| ask.unreadable), "{found:?}");
}

#[test]
fn a_tree_copy_too_large_to_walk_is_read_as_unknown() {
    let project = tempfile::tempdir().unwrap();
    let project_path = project.path().canonicalize().unwrap();
    let big = project_path.join("big");
    std::fs::create_dir(&big).unwrap();
    for index in 0..10_000 {
        std::fs::write(big.join(index.to_string()), "").unwrap();
    }
    for line in ["cp -a big copy", "bash -c 'cp -a big copy'"] {
        let large = asks(line, &project_path, &project_path);
        assert!(
            large
                .iter()
                .any(|ask| ask.unreadable && ask.copy_budget_only),
            "{large:?}"
        );
    }
    let single = asks("cp big/0 copy", &project_path, &project_path);
    assert!(!single.iter().any(|ask| ask.unreadable), "{single:?}");

    // A genuine link-resolution error must still ask even when the next
    // source exceeds the budget.
    std::os::unix::fs::symlink("loop", project_path.join("loop")).unwrap();
    let mixed = asks("cp -a loop big copy", &project_path, &project_path);
    assert!(
        mixed
            .iter()
            .any(|ask| ask.unreadable && !ask.copy_budget_only),
        "{mixed:?}"
    );
}

#[test]
fn unreadable_tree_copy_keeps_resolved_targets_and_command_asks() {
    let project = tempfile::tempdir().unwrap();
    let project = project.path().canonicalize().unwrap();
    std::fs::create_dir(project.join("good")).unwrap();
    std::fs::create_dir(project.join("bad")).unwrap();
    std::os::unix::fs::symlink("/usr/aft-copy-link", project.join("good/link")).unwrap();
    std::os::unix::fs::symlink("loop", project.join("bad/loop")).unwrap();

    let prefix = "touch /usr/aft-touch-before; cp -a good bad copy > /usr/aft-copy-log";
    for line in [prefix.to_owned(), format!("bash -c '{prefix}'")] {
        let line = format!("{line}; touch /usr/aft-touch-after");
        let found = asks(&line, &project, &project);
        assert_eq!(found.iter().filter(|ask| ask.unreadable).count(), 1);
        for path in [
            "/usr/aft-touch-before",
            "/usr/aft-copy-link",
            "/usr/aft-copy-log",
            "/usr/aft-touch-after",
        ] {
            assert!(
                found.iter().flat_map(|ask| &ask.targets).any(|target| {
                    target.path == Path::new(path) && target.operation == AccessOperation::Write
                }),
                "{line}: missing {path}: {found:?}"
            );
        }
        for command in [
            "touch /usr/aft-touch-before",
            "cp -a good bad copy",
            "touch /usr/aft-touch-after",
        ] {
            assert!(
                found.iter().any(|ask| {
                    !ask.unreadable
                        && ask
                            .patterns
                            .iter()
                            .any(|pattern| pattern.starts_with(command))
                }),
                "{line}: missing {command}: {found:?}"
            );
        }
    }
}

#[test]
fn unreadable_code_files_and_signal_traps_keep_known_absolute_targets() {
    let project = tempfile::tempdir().unwrap();
    let project = project.path().canonicalize().unwrap();
    let known = (PathBuf::from("/usr/aft-known"), Write);
    for (line, expected) in [
        (
            "source /proc/self/fd/0 > /usr/aft-known; touch relative",
            vec![(PathBuf::from("/proc/self/fd/0"), Read), known.clone()],
        ),
        (
            "trap 'cd /' USR1; touch /usr/aft-known; touch relative",
            vec![(PathBuf::from("/"), Read), known],
        ),
    ] {
        let found = asks(line, &project, &project);
        assert!(found.iter().any(|ask| ask.unreadable), "{line}: {found:?}");
        let targets = found
            .into_iter()
            .flat_map(|ask| {
                ask.targets
                    .into_iter()
                    .map(|grant| (grant.path, grant.operation))
            })
            .collect::<Vec<_>>();
        assert_eq!(targets, expected, "{line}");
    }
}
