//! Paths through a folder the kernel gives each process for itself
//! (`/proc/<pid>`, `/proc/self`, `/proc/thread-self`, `/dev/fd`). The scan
//! can't place such a path, so it asks for the exact command. It must also
//! ask for the folder, or a rule that denies outside folders has nothing to
//! match.
//!
//! No command is run. `/proc/4294967295` is above every process number, so
//! no process has that folder.

use std::path::Path;

use super::path_resolution::LOOKUPS;
use super::review_twenty_four_tests::{reads_inside, unknown_cwd};
use super::scan::UNKNOWN_CWD_PERMISSION_REASON;
use super::scanner_review_one_tests::{assert_rows, project, targets};
use super::{PermissionAsk, PermissionKind};
use crate::access_policy::AccessOperation::{self, Read, Write};
use crate::access_policy::GrantKind::{self, File, Subtree};

const PID: &str = "/proc/4294967295";

/// A line with the path, scope and access of the folder ask it must give.
type Row<'a> = (&'a str, &'a str, GrantKind, AccessOperation);

/// Whether the line asks for exactly itself, with nothing to allow always.
fn asks_exactly(asks: &[PermissionAsk], line: &str) -> bool {
    asks.iter().any(|ask| {
        ask.kind == PermissionKind::Bash
            && ask.patterns == [line]
            && ask.always.is_empty()
            && ask.reason.as_deref() == Some(UNKNOWN_CWD_PERMISSION_REASON)
    })
}

/// Each line asks for its folder and for the exact command.
fn assert_asks(rows: &[Row<'_>], scan: impl Fn(&str) -> Vec<PermissionAsk>) {
    let wrong: Vec<String> = rows
        .iter()
        .filter_map(|&(line, path, kind, operation)| {
            let asks = scan(line);
            let pattern = match kind {
                File => path.to_owned(),
                Subtree => format!("{path}/*"),
            };
            let folder = asks.iter().any(|ask| {
                ask.kind == PermissionKind::ExternalDirectory
                    && ask.patterns == [pattern.as_str()]
                    && ask.targets.iter().any(|target| {
                        target.path == Path::new(path)
                            && target.kind == kind
                            && target.operation == operation
                    })
            });
            (!folder || !asks_exactly(&asks, line)).then(|| format!("{line:?}: {asks:?}"))
        })
        .collect();
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// The project of [`project`] with the links `n -> /proc/4294967295`,
/// `n2 -> /proc/thread-self` and `me -> /proc/self`.
fn linked_project() -> (tempfile::TempDir, std::path::PathBuf) {
    let (temp, project) = project();
    std::os::unix::fs::symlink(PID, project.join("n")).unwrap();
    std::os::unix::fs::symlink("/proc/self", project.join("me")).unwrap();
    std::os::unix::fs::symlink("/proc/thread-self", project.join("n2")).unwrap();
    (temp, project)
}

/// A path that spells a process folder, or gets there from the working
/// folder, is asked for as written.
#[test]
fn a_spelled_process_path_asks_for_that_path_and_the_exact_command() {
    let (_temp, project) = project();
    let scan = |line: &str| super::scan::scan_with_project_root(line, &project, &project);
    let environ = "/proc/4294967295/environ";
    let out = "/proc/4294967295/cwd/y";
    assert_asks(
        &[
            ("cat /proc/4294967295/environ", environ, File, Read),
            (
                r"tr '\0' '\n' < /proc/4294967295/environ",
                environ,
                File,
                Read,
            ),
            ("xargs -0 < /proc/4294967295/environ", environ, File, Read),
            ("cp /proc/4294967295/environ ./e", environ, File, Read),
            ("mv /proc/4294967295/cwd/y ./e", out, File, Write),
            ("cp f /proc/4294967295/cwd/y", out, File, Write),
            ("echo x > /proc/4294967295/cwd/y", out, File, Write),
            ("{ echo x; } >> /proc/4294967295/cwd/y", out, File, Write),
            ("touch /proc/4294967295/cwd/y", out, File, Write),
            ("cat /proc/self/environ", "/proc/self/environ", File, Read),
            (
                "cat /proc/thread-self/environ",
                "/proc/thread-self/environ",
                File,
                Read,
            ),
            (
                "cat /proc/self/root/etc/hostname",
                "/proc/self/root/etc/hostname",
                File,
                Read,
            ),
            ("cat /dev/fd/3/x", "/dev/fd/3/x", File, Read),
            // The kernel always puts a folder there.
            (
                "cat /proc/4294967295/fd",
                "/proc/4294967295/fd",
                Subtree,
                Read,
            ),
            // The second command writes through the open descriptor.
            (
                "exec 4< /proc/4294967295/cwd/y; echo x > /dev/fd/4",
                out,
                File,
                Write,
            ),
            ("cd /proc && cat 4294967295/environ", environ, File, Read),
            (
                "tar -C /proc/4294967295/cwd -xf a.tar",
                "/proc/4294967295/cwd",
                Subtree,
                Write,
            ),
            (
                "git -C /proc/4294967295/cwd status",
                "/proc/4294967295/cwd",
                Subtree,
                Write,
            ),
            (
                "git --git-dir=/proc/4294967295/cwd/.git log",
                "/proc/4294967295/cwd/.git",
                Subtree,
                Write,
            ),
        ],
        scan,
    );
}

/// A `..` can lead out of the process folder to a place the text does not
/// give, so the ask is for the process folder and not for the folded text.
#[test]
fn a_path_that_leaves_the_process_folder_asks_for_the_process_folder() {
    let (_temp, project) = project();
    let scan = |line: &str| super::scan::scan_with_project_root(line, &project, &project);
    assert_asks(
        &[
            (
                "cat /proc/self/cwd/../../../etc/hostname",
                "/proc/self",
                Subtree,
                Read,
            ),
            ("echo x > /dev/fd/../cwd/x", "/dev/fd", Subtree, Write),
            ("cat /proc/self/cwd/../f", "/proc/self", Subtree, Read),
            ("cat /proc/self/cwd/a/../f*", "/proc/self", Subtree, Read),
            ("cd /proc/self/cwd/.. && cat f", "/proc/self", Subtree, Read),
        ],
        scan,
    );
}

/// `cd` shortens `..` as text before it follows a link, so it can enter an
/// ordinary folder. `cd -P`, and a folder that does not exist under the
/// shortened name, go through the link.
#[test]
fn a_cd_with_parent_steps_asks_for_the_folder_it_enters() {
    let (_temp, project) = project();
    let scan = |line: &str| super::scan::scan_with_project_root(line, &project, &project);
    let line = "cd /proc/self/../../etc && cat passwd";
    let asks = scan(line);
    assert!(targets(&asks).count() > 0, "{asks:?}");
    assert!(
        targets(&asks).all(|target| target.path.starts_with("/etc")),
        "{asks:?}"
    );
    assert!(!unknown_cwd(&asks), "{asks:?}");
    assert_asks(
        &[
            (
                "cd -P /proc/self/../../etc && cat passwd",
                "/proc/self",
                Subtree,
                Read,
            ),
            (
                "cd /proc/self/cwd/../../aft-none && cat f",
                "/proc/self",
                Subtree,
                Read,
            ),
        ],
        scan,
    );
}

/// The line removes the folder that the shortened path names, so the `cd`
/// may go through the link instead.
#[test]
fn a_cd_to_a_folder_the_line_removes_asks_for_the_process_folder() {
    let (_temp, project) = linked_project();
    std::fs::create_dir(project.join("dd")).unwrap();
    let scan = |line: &str| super::scan::scan_with_project_root(line, &project, &project);
    let kept = scan("cd me/../dd && cat f");
    assert!(!unknown_cwd(&kept), "{kept:?}");
    assert_asks(
        &[(
            "rm -rf dd; cd me/../dd && cat f",
            "/proc/self",
            Subtree,
            Write,
        )],
        scan,
    );
}

/// Through a symlink, on disk or made by the line, the ask is for the
/// process folder with the part of the path behind the link.
#[test]
fn a_link_into_a_process_folder_asks_for_the_path_behind_it() {
    let (_temp, project) = linked_project();
    let scan = |line: &str| super::scan::scan_with_project_root(line, &project, &project);
    let environ = "/proc/4294967295/environ";
    let out = "/proc/4294967295/cwd/x";
    let hostname = "/proc/self/root/etc/hostname";
    assert_asks(
        &[
            ("cat n/environ", environ, File, Read),
            ("cp n/environ ./e", environ, File, Read),
            ("cp f n/cwd/x", out, File, Write),
            ("echo x > n/cwd/x", out, File, Write),
            ("cat me/root/etc/hostname", hostname, File, Read),
            ("cat n", PID, Subtree, Read),
            // The text after the link leads out of the process folder.
            ("cat n/cwd/../x", PID, Subtree, Read),
            // Links of the kernel into `/proc/self`.
            ("cat /proc/mounts", "/proc/self/mounts", File, Read),
            ("cat /proc/net/tcp", "/proc/self/net/tcp", File, Read),
            (
                "ln -s /proc/self link && cat link/root/etc/hostname",
                hostname,
                File,
                Read,
            ),
            (
                "ln -s /proc/4294967295 link && echo x > link/cwd/x",
                out,
                File,
                Write,
            ),
            (
                "ln -s /proc link && cat link/4294967295/environ",
                environ,
                File,
                Read,
            ),
            // A link to a link: each one adds the part behind it.
            (
                "ln -s n/cwd one; ln -sT one/a two; cat two/b",
                "/proc/4294967295/cwd/a/b",
                File,
                Read,
            ),
            (
                "ln -s /proc/4294967295 link; cd link && cat environ",
                PID,
                Subtree,
                // `ln` writes, so each folder of the line counts as written.
                Write,
            ),
        ],
        scan,
    );
}

/// A pattern in `/proc` that can match a process folder has one ask for
/// `/proc`. Other processes can be there when the command runs.
#[test]
fn a_pattern_in_proc_that_can_match_a_process_asks_for_proc() {
    let (_temp, project) = project();
    let scan = |line: &str| {
        let asks = super::scan::scan_with_project_root(line, &project, &project);
        assert_eq!(targets(&asks).count(), 1, "{line}: {asks:?}");
        asks
    };
    assert_asks(
        &[
            ("cat /proc/s*/environ", "/proc", Subtree, Read),
            ("cat /proc/self*/status", "/proc", Subtree, Read),
            ("cat /proc/t?read-self/environ", "/proc", Subtree, Read),
            ("cat /proc/s*/cwd/aft-none*.txt", "/proc", Subtree, Read),
            ("cat /proc/1*/environ", "/proc", Subtree, Read),
            ("cat /proc/*/environ", "/proc", Subtree, Read),
            ("cat /proc/[0-9]*/environ", "/proc", Subtree, Read),
            // A word that starts with a pattern may become an option, so the
            // folder of the line counts as written.
            ("cd /proc && cat */environ", "/proc", Subtree, Write),
            ("rm /proc/*/cwd/x", "/proc", Subtree, Write),
            ("ln -s a b && cat /proc/s*/environ", "/proc", Subtree, Read),
        ],
        scan,
    );
}

/// Every match of a pattern has its ask, those through links into process
/// folders and the others. A pattern that goes on in a process folder is not
/// listed there, so its ask is for that folder.
#[test]
fn a_pattern_asks_for_each_place_it_matches() {
    let (_temp, project) = linked_project();
    std::os::unix::fs::symlink("/etc", project.join("e")).unwrap();
    let scan = |line: &str| super::scan::scan_with_project_root(line, &project, &project);
    assert_asks(
        &[
            ("cat */passw*", "/etc/passwd", File, Read),
            ("cat */passw*", "/proc/self", Subtree, Read),
            ("cat */passw*", PID, Subtree, Read),
            ("cat < */passwd", "/etc/passwd", File, Read),
            ("cat < */passwd", "/proc/self/passwd", File, Read),
            ("ninja -C */aft-none", "/etc/aft-none", File, Write),
            ("ninja -C */aft-none", "/proc/self/aft-none", Subtree, Write),
            ("cat */environ", "/proc/4294967295/environ", File, Read),
            ("cat */environ", "/proc/self/environ", File, Read),
            ("cat */environ", "/proc/thread-self/environ", File, Read),
            ("cat m*/environ", "/proc/self/environ", File, Read),
            ("cat me*/environ", "/proc/self/environ", File, Read),
            ("cat m*", "/proc/self", Subtree, Read),
            ("cat m*/cwd/aft-none*.txt", "/proc/self/cwd", Subtree, Read),
            ("cat me/e*", "/proc/self", Subtree, Read),
            ("cat /proc/4294967295/e*", PID, Subtree, Read),
            ("cat /pr?c/*/status", "/proc", Subtree, Read),
        ],
        scan,
    );
    // The name of a folder behind a link is not a pattern.
    std::fs::create_dir(project.join("we[ird]")).unwrap();
    std::os::unix::fs::symlink("we[ird]", project.join("w")).unwrap();
    std::os::unix::fs::symlink("/etc/hostname", project.join("we[ird]/host")).unwrap();
    let asks = scan("cat w/h*");
    let found: Vec<_> = targets(&asks).map(|target| target.path.as_path()).collect();
    assert_eq!(found, [Path::new("/etc/hostname")], "{asks:?}");
    // The scope is not wider than the matches.
    let asks = scan("cat m*/environ");
    assert_eq!(targets(&asks).count(), 1, "{asks:?}");
}

/// The listing of a pattern is kept for the rest of the line. Its process
/// folders must come back with it, or the write of the second command is lost.
#[test]
fn a_pattern_written_twice_keeps_its_process_folder() {
    let (_temp, project) = linked_project();
    let scan = |line: &str| super::scan::scan_with_project_root(line, &project, &project);
    assert_asks(
        &[("cat m*/passw*; rm m*/passw*", "/proc/self", Subtree, Write)],
        scan,
    );
}

/// A pattern looks up the names of its fixed part. The folders it finds from
/// there without a link are not walked again, however many there are.
#[test]
fn a_pattern_walks_no_folder_that_it_reaches_without_a_link() {
    let (_temp, project) = project();
    for (tree, count) in [("one", 1), ("many", 6)] {
        for outer in 0..count {
            for inner in 0..count {
                let folder = project.join(format!("{tree}/a{outer}/b{inner}"));
                std::fs::create_dir_all(&folder).unwrap();
                std::fs::write(folder.join("x.rs"), "").unwrap();
            }
        }
    }
    let lookups = |line: &str| {
        LOOKUPS.set(0);
        super::scan::scan_with_project_root(line, &project, &project);
        LOOKUPS.get()
    };
    let one = lookups("cat one/*/*/*.rs");
    let plain = lookups("cat one/a0/b0/x.rs");
    assert!(plain > 0);
    assert_eq!(lookups("cat many/*/*/*.rs"), one);
    assert!(one <= 3 * plain, "{one} for a pattern, {plain} without");
}

/// Each line has a part that the scan can't read, and its unreadable ask
/// names the place.
fn assert_unreadable_asks(rows: &[Row<'_>], scan: impl Fn(&str) -> Vec<PermissionAsk>) {
    let mut wrong = Vec::new();
    for &(line, path, kind, operation) in rows {
        let asks = scan(line);
        let named = asks
            .iter()
            .filter(|ask| ask.unreadable)
            .flat_map(|ask| &ask.targets)
            .any(|target| {
                target.path == Path::new(path)
                    && target.kind == kind
                    && target.operation == operation
            });
        if !named {
            wrong.push(format!("{line:?}: {asks:?}"));
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// A line with a part that the scan can't read still names its process
/// paths, as it does its ordinary ones.
#[test]
fn an_unreadable_line_keeps_its_process_paths() {
    let (_temp, project) = linked_project();
    let scan = |line: &str| super::scan::scan_with_project_root(line, &project, &project);
    let environ = "/proc/4294967295/environ";
    let out = "/proc/4294967295/cwd/y";
    assert_unreadable_asks(
        &[
            ("cat /etc/passwd; $X", "/etc/passwd", File, Read),
            ("cat /proc/4294967295/environ; $X", environ, File, Read),
            // `$X` can write through a descriptor alias when the line names `/proc`.
            ("cat < /proc/4294967295/environ; $X", environ, File, Write),
            ("cp f /proc/4294967295/cwd/y; $X", out, File, Write),
            ("echo x > /proc/4294967295/cwd/y; $X", out, File, Write),
            ("cd /proc/4294967295; $X", PID, Subtree, Read),
            ("cat /proc/mounts; $X", "/proc/self/mounts", File, Read),
            // `cd` goes through the link here, as with `cd -P`.
            (
                "set -P; cd /proc/self/../../etc",
                "/proc/self",
                Subtree,
                Read,
            ),
            (
                "bash -c 'cat /proc/4294967295/environ'; $X",
                environ,
                File,
                Read,
            ),
            ("bash -c 'cd /proc/4294967295'; $X", PID, Subtree, Read),
        ],
        scan,
    );
}

/// The file of a script counts as well.
#[test]
fn an_unreadable_line_keeps_its_script_file() {
    let (_temp, project) = project();
    let scan = |line: &str| super::scan::scan_with_project_root(line, &project, &project);
    let file = "/proc/4294967295/cwd/x.sh";
    assert_unreadable_asks(
        &[
            ("bash /proc/4294967295/cwd/x.sh; $X", file, File, Read),
            ("source /proc/4294967295/cwd/x.sh; $X", file, File, Read),
        ],
        scan,
    );
}

/// A word that the command uses only as a folder asks for all of it.
#[test]
fn an_unreadable_line_keeps_the_folders_it_names() {
    let (_temp, project) = project();
    let scan = |line: &str| super::scan::scan_with_project_root(line, &project, &project);
    let folder = "/proc/4294967295/cwd/sub";
    assert_unreadable_asks(
        &[
            ("cd /proc/4294967295/cwd/sub; $X", folder, Subtree, Read),
            ("pushd /proc/4294967295/cwd/sub; $X", folder, Subtree, Read),
            (
                "cp -t /proc/4294967295/cwd/sub f; $X",
                folder,
                Subtree,
                Write,
            ),
        ],
        scan,
    );
}

/// Bash shortens the path of a `cd` first, also from one process folder to
/// another.
#[test]
fn a_cd_that_shortens_to_a_process_folder_asks_for_that_folder() {
    let (_temp, project) = project();
    let scan = |line: &str| super::scan::scan_with_project_root(line, &project, &project);
    assert_asks(
        &[(
            "cd /proc/self/cwd/../../4294967295 && cat f",
            PID,
            Subtree,
            Read,
        )],
        scan,
    );
}

/// A listing that passes its limit keeps the process places that are known
/// by then, and the line still asks for the exact command.
#[test]
fn a_listing_over_its_limit_keeps_the_known_process_places() {
    let fill = |folder: &Path| {
        for index in 0..2_100 {
            std::fs::write(folder.join(format!("me{index}")), "").unwrap();
        }
    };
    // The fixed start of the pattern is a link itself.
    let (_temp, project) = linked_project();
    fill(&project);
    let scan = |line: &str| super::scan::scan_with_project_root(line, &project, &project);
    assert_asks(&[("cat me*/status", "/proc/self", Subtree, Read)], scan);
    // The second wildcard finds the link, and the third one passes the limit.
    let (_temp, project) = linked_project();
    let deep = project.join("d/e");
    std::fs::create_dir_all(&deep).unwrap();
    fill(&deep);
    let scan = |line: &str| super::scan::scan_with_project_root(line, &project, &project);
    assert_asks(&[("cat */*/*/x", "/proc/self", Subtree, Read)], scan);
}

/// A pattern for process numbers stands for a process only in `/proc`. In
/// another folder the files it matches count, also next to a link named `self`.
#[test]
fn a_number_pattern_outside_proc_asks_for_the_files_it_matches() {
    let (_temp, project) = linked_project();
    std::os::unix::fs::symlink("/proc/self", project.join("self")).unwrap();
    std::os::unix::fs::symlink("/etc/hostname", project.join("1file")).unwrap();
    std::os::unix::fs::symlink("/proc", project.join("procs")).unwrap();
    let scan = |line: &str| super::scan::scan_with_project_root(line, &project, &project);
    let asks = scan("cat 1*");
    assert!(!unknown_cwd(&asks), "{asks:?}");
    let found: Vec<_> = asks
        .iter()
        .filter(|ask| ask.kind == PermissionKind::ExternalDirectory)
        .flat_map(|ask| &ask.targets)
        .map(|target| target.path.as_path())
        .collect();
    assert_eq!(found, [Path::new("/etc/hostname")], "{asks:?}");
    assert_asks(
        &[
            ("cat procs/1*/environ", "/proc", Subtree, Read),
            ("cat pr*/1*/environ", "/proc", Subtree, Read),
        ],
        scan,
    );
}

/// Going into a process folder keeps both asks, and the folder is written
/// only when the line can write there.
#[test]
fn changing_into_a_process_folder_asks_for_it_and_the_exact_command() {
    let (_temp, project) = linked_project();
    let scan = |line: &str| super::scan::scan_with_project_root(line, &project, &project);
    let cwd = "/proc/4294967295/cwd";
    assert_asks(
        &[
            ("cd /proc/4294967295 && cat environ", PID, Subtree, Read),
            ("cd /proc/4294967295/cwd && make", cwd, Subtree, Write),
            (
                "cd /proc && cd 4294967295 && cat environ",
                PID,
                Subtree,
                Read,
            ),
            ("cd -P /proc/4294967295 && cat environ", PID, Subtree, Read),
            ("cd n && cat environ", PID, Subtree, Read),
            (
                "command cd /proc/4294967295/cwd && make",
                cwd,
                Subtree,
                Write,
            ),
            ("pushd /proc/4294967295 && cat environ", PID, Subtree, Read),
            ("pushd n && cat environ", PID, Subtree, Read),
            ("env -C /proc/4294967295 cat environ", PID, Subtree, Read),
            ("env -C n cat environ", PID, Subtree, Read),
            ("env -C /proc/4294967295/cwd rm x", cwd, Subtree, Write),
            (
                "env -C /proc/self/cwd make",
                "/proc/self/cwd",
                Subtree,
                Write,
            ),
        ],
        scan,
    );
}

/// The asks of `line`, in an order that does not matter.
fn sorted(asks: Vec<PermissionAsk>) -> Vec<String> {
    let mut asks: Vec<String> = asks.iter().map(|ask| format!("{ask:?}")).collect();
    asks.sort();
    asks
}

/// A process path gets every ask that an ordinary outside path gets at the
/// same place, with the same scope and access but nothing to save, and the
/// exact command.
#[test]
fn a_process_path_asks_like_an_ordinary_path_and_for_the_exact_command() {
    let (_temp, project) = project();
    let scan = |line: &str| super::scan::scan_with_project_root(line, &project, &project);
    let files = [
        "cat {}",
        "cat < {}",
        "echo x > {}",
        "> {}",
        "{ echo x; } > {}",
        "cp f {}",
        "cp {} f",
        "mv {} f",
        "rm {}",
        "touch {}",
        "ln {} g",
    ];
    let folders = [
        "cd {}",
        "pushd {}",
        "command cd {}",
        "cat {}",
        "rm -r {}",
        "cp f {}",
        "cp -t {} f",
        "cp f f {}",
        "tar -C {} -xf a.tar",
        "make -C {}",
        "git -C {} status",
        "find {} -delete",
        "env -C {} make",
        "split f {}/x",
    ];
    let places = [
        (&files[..], "/usr/aft-none", "/proc/4294967295/cwd/aft-none"),
        (&folders[..], "/usr", "/proc/4294967295/cwd"),
        (&folders[..], "/usr", "/proc/4294967295/root"),
    ];
    let mut wrong = Vec::new();
    for (lines, ordinary, process) in places {
        for line in lines {
            let line = line.replace("{}", process);
            let mut expected = scan(&line.replace(process, ordinary));
            for ask in &mut expected {
                for text in ask.patterns.iter_mut().chain(&mut ask.always) {
                    *text = text.replace(ordinary, process);
                }
                // The next command finds another folder there, so an answer
                // covers one call and there is nothing to save.
                if ask.kind == PermissionKind::ExternalDirectory {
                    ask.always.clear();
                }
                for target in &mut ask.targets {
                    let rest = target.path.strip_prefix(ordinary).unwrap();
                    // An empty rest must not add a `/` to the path.
                    target.path = match rest.as_os_str().is_empty() {
                        true => process.into(),
                        false => Path::new(process).join(rest),
                    };
                }
            }
            let asks = scan(&line);
            if !asks_exactly(&asks, &line) {
                wrong.push(format!("{line:?} has no exact ask: {asks:?}"));
                continue;
            }
            let others = asks.into_iter().filter(|ask| ask.reason.is_none());
            let (expected, others) = (sorted(expected), sorted(others.collect()));
            if expected != others {
                wrong.push(format!("{line:?} expected {expected:#?} got {others:#?}"));
            }
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// A folder that only the command's options or a final `/` tell is a folder.
#[test]
fn a_target_that_must_be_a_folder_asks_for_all_of_it() {
    let (_temp, project) = project();
    let scan = |line: &str| super::scan::scan_with_project_root(line, &project, &project);
    let folder = "/proc/4294967295/cwd/sub";
    assert_asks(
        &[
            ("cp -t /proc/4294967295/cwd/sub f", folder, Subtree, Write),
            ("cp f f /proc/4294967295/cwd/sub", folder, Subtree, Write),
            ("cp f /proc/4294967295/cwd/sub/", folder, Subtree, Write),
            (
                "tar -C /proc/4294967295/cwd/sub -xf a",
                folder,
                Subtree,
                Write,
            ),
        ],
        scan,
    );
}

/// The code can't be read, which asks for the exact command as well, but its
/// file has the folder ask of an ordinary script.
#[test]
fn a_script_in_a_process_folder_asks_for_its_file() {
    let (_temp, project) = project();
    let scan = |line: &str| super::scan::scan_with_project_root(line, &project, &project);
    let file = "/proc/4294967295/cwd/x.sh";
    assert_asks(
        &[
            ("source /proc/4294967295/cwd/x.sh", file, File, Read),
            (". /proc/4294967295/cwd/x.sh", file, File, Read),
            ("bash /proc/4294967295/cwd/x.sh", file, File, Read),
        ],
        scan,
    );
    for line in ["source /dev/stdin", "bash /dev/fd/3"] {
        let asks = scan(line);
        assert!(targets(&asks).next().is_none(), "{line}: {asks:?}");
    }
}

/// The shell's own streams and process substitutions name no folder, and
/// files in `/proc` that belong to no process are ordinary files.
#[test]
fn devices_and_ordinary_files_keep_their_asks() {
    let (_temp, project) = project();
    let scan = |line: &str| super::scan::scan_with_project_root(line, &project, &project);
    assert_rows(
        &[
            ("null", "echo x > /dev/null"),
            ("null-operand", "cat /dev/null"),
            ("stdin", "cat /dev/stdin"),
            ("stdin-input", "cat < /dev/stdin"),
            ("stdout", "echo x > /dev/stdout"),
            ("stderr", "echo x 2> /dev/stderr"),
            ("fd", "cat /dev/fd/1"),
            ("fd-output", "echo x > /dev/fd/1"),
            ("fd-copy", "cp /dev/fd/3 ./e"),
            ("substitution", "cat <(echo x)"),
            ("substitutions", "diff <(echo x) <(echo y)"),
            ("substitution-input", "cat < <(echo x)"),
        ],
        scan,
        reads_inside,
    );
    for (path, target, kind, pattern) in [
        ("/proc/meminfo", "/proc/meminfo", File, "/proc/meminfo"),
        ("/etc/hostname", "/etc/hostname", File, "/etc/hostname"),
        // These patterns match no process folder.
        ("/proc/?eminfo", "/proc", Subtree, "/proc/*"),
        ("/proc/[m]eminfo", "/proc", Subtree, "/proc/*"),
    ] {
        let asks = scan(&format!("cat {path}"));
        assert!(!unknown_cwd(&asks), "{asks:?}");
        let found: Vec<_> = asks
            .iter()
            .filter(|ask| ask.kind == PermissionKind::ExternalDirectory)
            .map(|ask| (ask.patterns.as_slice(), ask.targets.as_slice()))
            .collect();
        let target = crate::access_policy::AccessGrant {
            path: target.into(),
            kind,
            operation: Read,
        };
        assert_eq!(
            found,
            [(&[pattern.to_owned()][..], &[target][..])],
            "{asks:?}"
        );
    }
}
