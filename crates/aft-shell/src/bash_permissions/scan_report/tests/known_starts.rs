//! Paths of which only the first folders are known.

use super::*;

type Known = (String, AccessOperation, bool);

fn folder(path: &str, access: AccessOperation) -> Known {
    (path.to_owned(), access, true)
}

#[test]
fn a_path_with_a_known_start_names_its_folder() {
    let world = world();
    let mut wrong = Vec::new();
    for (words, outside) in [
        ("cat @/archive/$F", vec![folder("@/archive", Read)]),
        (
            "cat ../archive/old/$F/x",
            vec![folder("@/archive/old", Read)],
        ),
        ("cat ../archive/ol$F", vec![folder("@/archive", Read)]),
        ("cat \"@/archive/$F\"", vec![folder("@/archive", Read)]),
        ("cat '@/archive'/$(ls)", vec![folder("@/archive", Read)]),
        ("cat @/new/a/`ls`", vec![folder("@/new/a", Read)]),
        ("rm -r ../archive/$X", vec![folder("@/archive", Write)]),
        (
            "cat \"$PWD/../archive/$F\"",
            vec![folder("@/archive", Read)],
        ),
        ("cat < ../archive/$F", vec![folder("@/archive", Read)]),
        ("make > ../archive/$F", vec![folder("@/archive", Write)]),
        ("mkdir @/archive/{a,b}", vec![folder("@/archive", Write)]),
        (
            "tar -cf ../archive/$F.tar src",
            vec![folder("@/archive", Write)],
        ),
        (
            "tar -xf a.tar -C ../archive -C old/$F",
            vec![folder("@/archive", Write), folder("@/archive/old", Write)],
        ),
        (
            "git -C ../archive/$F status",
            vec![folder("@/archive", Write)],
        ),
        (
            "git -C \"../archive/$F\" status",
            vec![folder("@/archive", Write)],
        ),
        (
            "git -C .. --git-dir=archive/$F status",
            vec![folder("@/archive", Write), folder("@", Write)],
        ),
        ("cd ../archive/$F", vec![folder("@/archive", Read)]),
        (
            "timeout 5 bash -c 'cat ../archive/$F'",
            vec![folder("@/archive", Read)],
        ),
        // The folder is above the project, but nothing says that the line
        // stays outside.
        ("cat ../$F", vec![folder("@", Read)]),
        // No start is known, or it says nothing.
        ("cat $F ${F}/x $F/../archive/a.log", vec![]),
        ("cat $HOMEX/a/$F '$HOME'/a/$F", vec![]),
        ("cat /$F", vec![]),
        // Not `/tmp`, which is a link to another folder on macOS.
        ("cat /usr/../$F", vec![]),
        ("cd $F && cat ../archive/$F", vec![]),
        ("cat <<< @/archive/$F", vec![]),
        // The start lies in the project.
        ("cat src/$F ./$F", vec![]),
    ] {
        let sorted = |mut places: Vec<Known>| {
            places.sort_by(|a, b| a.0.cmp(&b.0));
            places
        };
        let expected = sorted(outside);
        let report = world.report(words);
        let found = sorted(world.places(&report.outside));
        if found != expected {
            wrong.push(format!("{words}: {found:?}"));
        }
        if words != "cat <<< @/archive/$F" && report.unreadable.is_empty() {
            wrong.push(format!("{words}: readable"));
        }
        // The same in a line that the scanner can't read for another reason.
        let line = format!("X=1; {words}");
        let found = sorted(world.outside(&line));
        if found != expected {
            wrong.push(format!("{line}: {found:?}"));
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// AFT takes `command` for a program that can write, so its `cd` counts as one.
#[test]
fn a_folder_change_has_the_access_of_the_line() {
    let world = world();
    for (line, access) in [
        ("cd ../archive/$F && cat a.log", Read),
        ("cd ../archive/$F && rm a.log", Write),
        ("command cd ../archive/$F", Write),
    ] {
        assert_eq!(world.outside(line), [folder("@/archive", access)], "{line}");
    }
}

#[test]
fn a_start_in_the_home_folder_is_known() {
    let world = world();
    let home = std::env::var("HOME").unwrap();
    for line in [
        "cat ~/x/$F",
        "cat $HOME/x/$F",
        "cat \"${HOME}/x/$F\"",
        "cat \"$HOME\"/x/$F",
    ] {
        let report = world.report(line);
        let [place] = report.outside.as_slice() else {
            panic!("{line}: {report:?}");
        };
        assert_eq!(place.path, Path::new(&home).join("x"), "{line}");
    }
    // The line gives the variable another value.
    let report = world.report("HOME=/srv; cat $HOME/x/$F ~/x/$F");
    assert_eq!(report.outside, []);
}

// Git Bash has a `/proc` of its own, which is no folder on the disk.
#[cfg(unix)]
#[test]
fn a_process_folder_is_the_folder_of_all_processes() {
    let world = world();
    let report = world.report("cat /proc/$P/cmdline");
    assert_eq!(world.places(&report.outside), [folder("/proc", Read)]);
    assert_eq!(reasons(&report), [Reason::Dynamic]);
}

#[cfg(unix)]
#[test]
fn a_known_start_shows_where_its_link_leads() {
    let world = world();
    std::os::unix::fs::symlink(world.base.join("drafts"), world.project.join("shared")).unwrap();
    for line in ["cat shared/$F", "cat < shared/$F", "X=1; cat shared/$F"] {
        let report = world.report(line);
        let [place] = report.outside.as_slice() else {
            panic!("{line}: {report:?}");
        };
        assert_eq!(world.short(&place.path), "@/shop/shared", "{line}");
        assert_eq!(world.short(&place.leads_to), "@/drafts", "{line}");
        assert!(place.folder, "{line}");
    }
    // `cd` shortens `shared/..` to the project, and `cat` doesn't.
    assert_eq!(world.outside("cd shared/../$F"), []);
    assert_eq!(world.outside("cat shared/../$F"), [folder("@", Read)]);
}
