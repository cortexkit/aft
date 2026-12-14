//! Outside writes the scan reported as reads or not at all: paths through
//! `/proc/self/cwd` and its kin, launchers that change folder, tools that
//! write their operands, and copies past the link budget.
//!
//! `/usr` is the outside folder: the system temp folder is exempt from
//! folder asks, so an outside folder must lie elsewhere. No command is run;
//! the scan only reads the disk.

#![cfg(unix)]

use std::path::{Path, PathBuf};

use super::review_twenty_four_tests::{failures, unknown_cwd};
use super::{PermissionAsk, PermissionKind};
use crate::access_policy::AccessOperation;

/// A project below the crate's `target` folder, outside the system temp
/// folder, holding the file `f` and the link `p -> /proc/self/cwd`.
pub(super) fn project() -> (tempfile::TempDir, PathBuf) {
    let scratch = std::env::current_dir()
        .unwrap()
        .join("target/bash-scanner-review-1");
    std::fs::create_dir_all(&scratch).unwrap();
    let temp = tempfile::tempdir_in(scratch).unwrap();
    let project = std::fs::canonicalize(temp.path()).unwrap();
    std::fs::write(project.join("f"), "").unwrap();
    std::os::unix::fs::symlink("/proc/self/cwd", project.join("p")).unwrap();
    assert!(!super::is_system_temp_path(&project));
    (temp, project)
}

/// The scanning process's own working folder, as the project folder of a
/// daemon started in it.
fn own_folder() -> PathBuf {
    std::fs::canonicalize(std::env::current_dir().unwrap()).unwrap()
}

pub(super) fn targets(
    asks: &[PermissionAsk],
) -> impl Iterator<Item = &crate::access_policy::AccessGrant> {
    asks.iter()
        .filter(|ask| ask.kind == PermissionKind::ExternalDirectory)
        .flat_map(|ask| ask.targets.iter())
}

/// The line asks to write `/usr` or a place below it, and reports nothing
/// in the scanning process's own folder.
pub(super) fn writes_usr(asks: &[PermissionAsk]) -> bool {
    let own = own_folder();
    targets(asks)
        .any(|target| target.path.starts_with("/usr") && target.operation == AccessOperation::Write)
        && !targets(asks).any(|target| target.path.starts_with(&own))
}

fn reads_usr_only(asks: &[PermissionAsk]) -> bool {
    targets(asks).any(|target| target.path == Path::new("/usr"))
        && targets(asks).all(|target| {
            target.path != Path::new("/usr") || target.operation == AccessOperation::Read
        })
}

pub(super) fn assert_rows(
    rows: &[(&str, &str)],
    scan: impl Fn(&str) -> Vec<PermissionAsk>,
    ok: impl Fn(&[PermissionAsk]) -> bool,
) {
    let wrong = failures(rows, scan, ok);
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// A write through `/proc/self/cwd` lands in the shell's folder, which `cd`
/// made `/usr`; resolving the path in the scanner gave the scanner's
/// folder, and the folder itself counted as only read.
#[test]
fn a_write_through_the_process_folder_writes_the_working_folder() {
    let (_temp, project) = project();
    let scan = |line: &str| super::scan::scan_with_project_root(line, &project, &project);
    let link = format!("cd /usr && echo x > {}/p/pwned", project.display());
    let rows = [
        ("1", "cd /usr && echo x > /proc/self/cwd/pwned"),
        ("7", "cd /usr && echo x >> /proc/self/cwd/../../usr/y"),
        ("pid", "cd /usr && echo x > /proc/1/cwd/x"),
        ("root", "cd /usr && echo x > /proc/self/root/usr/x"),
        ("fd", "cd /usr && echo x > /proc/self/fd/../cwd/x"),
        ("link", link.as_str()),
    ];
    assert_rows(&rows, scan, writes_usr);
    // Devices and plain absolute targets keep the folder a read.
    let controls = [
        ("null", "cd /usr && echo x > /dev/null"),
        ("stderr", "cd /usr && cat f 2> /dev/stderr"),
        ("fd1", "cd /usr && cat f > /dev/fd/1"),
    ];
    assert_rows(&controls, scan, reads_usr_only);
    let absolute = scan("cd /usr && cat f > /usr/abs");
    assert!(reads_usr_only(&absolute), "{absolute:?}");
    assert!(
        targets(&absolute).any(|target| target.path == Path::new("/usr/abs")
            && target.operation == AccessOperation::Write),
        "{absolute:?}"
    );
}

/// The same lines when the scanning process runs in the project, where
/// `/proc/self/cwd` resolved in the scanner names the project and the write
/// vanished.
#[test]
fn a_write_through_the_process_folder_from_a_scanner_in_the_project() {
    let project = own_folder();
    let scan = |line: &str| super::scan::scan_with_project_root(line, &project, &project);
    let rows = [
        ("2", "cd /usr && echo x > /proc/self/cwd/pwned"),
        ("3", "cd /usr && cat f >> /proc/thread-self/cwd/pwned"),
        ("4", "cd /usr && cat f > /dev/fd/../cwd/x"),
        ("5", "cd /usr && ls > /proc/self/cwd/../usr/x"),
    ];
    assert_rows(&rows, scan, writes_usr);
    // The bash tool started in the outside folder.
    let outside =
        |line: &str| super::scan::scan_with_project_root(line, &project, Path::new("/usr"));
    assert_rows(
        &[("6", "echo x > /proc/self/cwd/pwned")],
        outside,
        writes_usr,
    );
}

/// Any command's path through a per-process folder can't be placed: the
/// scanner would resolve it to its own folder, here the project.
#[test]
fn a_path_through_the_process_folder_asks_for_the_exact_command() {
    let project = own_folder();
    let scan = |line: &str| super::scan::scan_with_project_root(line, &project, &project);
    let rows = [
        ("touch", "touch /proc/self/cwd/x"),
        ("rm", "rm /proc/thread-self/cwd/x"),
        ("cp", "cp f /dev/fd/../cwd/x"),
        ("redirect", "echo x > /proc/self/cwd/x"),
        ("cd", "cd /proc/self/cwd/sub && touch x"),
        ("cd-make", "cd /proc/self/root/usr && make"),
    ];
    assert_rows(&rows, scan, unknown_cwd);
}

/// A launcher that moves to a folder runs its command there: the folder is
/// checked like a starting folder, and one the scan can't place asks for the
/// exact command even when the command names no path.
#[test]
fn a_launcher_that_changes_folder_reports_that_folder() {
    let (_temp, project) = project();
    let scan = |line: &str| super::scan::scan_with_project_root(line, &project, &project);
    let rows = [
        ("env", "env -C /usr git clean -fdx"),
        ("env-long", "env --chdir=/usr git clean -fdx"),
        ("env-make", "env -C /usr make"),
        ("env-rm", "env -C /usr rm -rf lib"),
        ("env-last", "env -C . -C /usr make"),
        ("nice", "nice env -C /usr make"),
        ("exec", "exec env -C /usr make"),
        ("sudo", "sudo -D /usr make"),
        ("sudo-long", "sudo --chdir=/usr make"),
        ("sudo-root", "sudo -R /usr make"),
        ("chroot", "chroot /usr make"),
        ("chroot-reader", "chroot /usr cat /x"),
        ("nice-chroot", "nice chroot /usr make"),
    ];
    assert_rows(&rows, scan, writes_usr);
    let unknown = [
        ("env", "env -C \"$X\" make"),
        ("env-long", "env --chdir=\"$X\" make"),
        ("sudo", "sudo -D \"$X\" make"),
        ("nice", "nice env -C \"$X\" make"),
    ];
    assert_rows(&unknown, scan, unknown_cwd);
    let unreadable = [("bwrap", "bwrap --bind / / --chdir /usr make")];
    assert_rows(&unreadable, scan, super::redirect_args_tests::unreadable);
    // A reader keeps the folder a read; a folder in the project asks nothing.
    let reader = scan("env -C /usr cat f");
    assert!(reads_usr_only(&reader), "{reader:?}");
    let inside = [("dot", "env -C . make"), ("dot-rm", "env -C . rm f")];
    assert_rows(&inside, scan, super::review_twenty_four_tests::reads_inside);
}

/// Tools that write their operands or an output option outside the project
/// get a folder ask for what they write; a form whose writes can't be
/// placed asks for the exact command or is unreadable.
#[test]
fn tools_that_write_their_operands_report_what_they_write() {
    let (_temp, project) = project();
    std::os::unix::fs::symlink("/usr", project.join("lnk")).unwrap();
    let scan = |line: &str| super::scan::scan_with_project_root(line, &project, &project);
    let rows = [
        ("find-delete", "find /usr -delete"),
        ("find-exec", "find /usr -name x -exec rm {} +"),
        ("find-options", "find -L /usr -name x -delete"),
        ("sed", "sed -i s/a/b/ /usr/x"),
        ("sed-link", "sed -i.bak s/a/b/ lnk/x"),
        ("sed-e", "sed -n -e s/a/b/ -i /usr/x"),
        ("sed-long", "sed --in-place -e s/a/b/ /usr/x"),
        ("perl", "perl -pi -e s/a/b/ /usr/x"),
        ("perl-suffix", "perl -i.bak -pe s/a/b/ /usr/x"),
        ("truncate", "truncate -s0 /usr/x"),
        ("dd", "dd if=f of=/usr/x"),
        ("sort", "sort -o /usr/x f"),
        ("sort-long", "sort --output=/usr/x f"),
        ("rmdir", "rmdir /usr/x"),
        ("unlink", "unlink /usr/x"),
        ("shred", "shred /usr/x"),
        ("mkfifo", "mkfifo /usr/x"),
        ("split", "split f /usr/x"),
        ("split-link", "split -l 10 f lnk/x"),
        ("patch-o", "patch -o /usr/x f p"),
        ("patch-file", "patch /usr/x p"),
        ("wget", "wget -O /usr/x http://e"),
        ("wget-prefix", "wget -P /usr http://e"),
        ("scp", "scp f /usr/x"),
        ("scp-options", "scp -P 22 host:f /usr/x"),
        ("cpio-pass", "cpio -pd /usr/x < list"),
    ];
    assert_rows(&rows, scan, writes_usr);
    let unknown = [
        ("unzip", "unzip -: a.zip"),
        ("unzip-cluster", "unzip -o: a.zip"),
        ("cpio", "cpio -id < a.cpio"),
        ("cpio-long", "cpio --extract < a.cpio"),
        ("dd", "dd if=f \"$out\""),
    ];
    assert_rows(&unknown, scan, unknown_cwd);
    let unreadable = [("podman", "podman run -v /usr:/m alpine rm -rf /m/x")];
    assert_rows(&unreadable, scan, super::redirect_args_tests::unreadable);
    for line in ["bash /usr/x.sh", "sh lnk/x.sh", "source /usr/x.sh"] {
        let asks = scan(line);
        assert!(
            targets(&asks).any(|target| target.path.starts_with("/usr")
                && target.path.ends_with("x.sh")
                && target.operation == AccessOperation::Read),
            "{line}: {asks:?}"
        );
    }
    let inside = [
        ("sed-read", "sed -n p f"),
        ("sed-inside", "sed -i s/a/b/ f"),
        ("find", "find . -delete"),
        ("find-read", "find /usr -name x -print"),
        ("sort", "sort -o out f"),
        ("perl", "perl -ne print f"),
        ("split", "split f out"),
        ("dd", "dd if=f of=g"),
        ("scp-remote", "scp f host:/usr/x"),
        ("cpio-relative", "cpio -id --no-absolute-filenames < a.cpio"),
        ("cpio-list", "cpio -it < a.cpio"),
        ("unzip", "unzip -o a.zip"),
    ];
    assert_rows(&inside, scan, super::review_twenty_four_tests::reads_inside);
}

/// Git's nominal readers can run programs from repository configuration,
/// which may create links or remove names, so for line ordering they count
/// as commands that may change names, as on the folder check.
#[test]
fn git_readers_may_change_names() {
    for line in ["git status", "git diff", "git log -1", "git rev-parse HEAD"] {
        let tree = super::scan::parse_tree(line).unwrap();
        let mut commands = Vec::new();
        super::scan::collect_commands(tree.root_node(), &mut commands);
        let reads = super::working_directory::reads_command(commands[0], line, &[], "git");
        assert_eq!(reads, Some(false), "{line}");
    }
}
