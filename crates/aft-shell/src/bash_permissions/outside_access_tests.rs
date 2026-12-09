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
        (
            "cd /usr && git status --short && git log -1 && git diff HEAD",
            Read,
        ),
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

    for (command, operation) in [
        ("git clean -fq", Write),
        ("printf x | tee w", Write),
        ("ls && git log -1", Read),
    ] {
        let found = targets(command, project.path(), &usr);
        assert_eq!(found, [(usr.clone(), operation)], "{command}");
    }
}

#[test]
fn link_sources_are_written_through_the_new_link() {
    let project = tempfile::tempdir().unwrap();
    let project_path = project.path().canonicalize().unwrap();
    let source = PathBuf::from("/usr/aft-in");
    for (command, operation) in [
        ("ln /usr/aft-in h", Write),
        ("ln -P /usr/aft-in h", Write),
        ("ln -s /usr/aft-in s", Write),
        ("ln -s /usr/aft-in", Write),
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
