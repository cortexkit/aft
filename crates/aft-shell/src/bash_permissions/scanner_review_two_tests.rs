//! Outside writes the scan missed after the first scanner review: writes
//! through a descriptor alias that reopen a file the line opened for
//! reading, per-process paths with an expansion, tool options that name or
//! hide the files a tool writes, and write targets the scan can't spell out.
//!
//! `/usr` is the outside folder (see `scanner_review_one_tests`). No
//! command is run; the scan only reads the disk.

#![cfg(unix)]

use std::path::{Path, PathBuf};

use super::redirect_args_tests::unreadable;
use super::review_twenty_four_tests::{reads_inside, unknown_cwd};
use super::scanner_review_one_tests::{assert_rows, project, targets, writes_usr};
use super::PermissionAsk;
use crate::access_policy::AccessOperation;

fn scanner(project: &Path) -> impl Fn(&str) -> Vec<PermissionAsk> + '_ {
    move |line: &str| super::scan::scan_with_project_root(line, project, project)
}

/// The line reads `/usr/x` and writes nothing outside.
fn reads_usr_x_only(asks: &[PermissionAsk]) -> bool {
    targets(asks).any(|target| target.path == Path::new("/usr/x"))
        && targets(asks).all(|target| target.operation == AccessOperation::Read)
        && !unknown_cwd(asks)
        && !unreadable(asks)
}

fn with_outside_link(project: &Path) -> PathBuf {
    let link = project.join("lnkf");
    std::os::unix::fs::symlink("/usr/aft-outside-file", &link).unwrap();
    link
}

/// On Linux, `/dev/stdin`, `/dev/stdout`, `/dev/stderr` and `/dev/fd/N`
/// lead to `/proc/self/fd/N`, and opening one opens the file behind that
/// descriptor again with the new mode: `echo x < f > /dev/stdin` truncates
/// and writes `f`. A line that writes to such an alias writes the files its
/// input redirects open.
#[test]
fn a_write_through_a_descriptor_alias_writes_the_input_files() {
    let (_temp, project) = project();
    with_outside_link(&project);
    let scan = scanner(&project);
    let rows = [
        ("stdin", "echo pwned < /usr/x > /dev/stdin"),
        ("fd3", "cat f 3</usr/x > /dev/fd/3"),
        ("stdout", "echo pwned 1</usr/x >/dev/stdout"),
        ("stderr", "true 2</usr/x 2>/dev/stderr"),
        ("cp", "cp f /dev/fd/3 3</usr/x"),
        ("tee", "echo pwned | tee /dev/fd/3 3</usr/x"),
        ("dd", "dd if=f of=/dev/stdin < /usr/x"),
        ("colon", ": < /usr/x > /dev/stdin"),
        ("append", "echo pwned < /usr/x >> /dev/fd/0"),
        ("exec", "exec 3</usr/x; echo pwned > /dev/fd/3"),
        ("pipe", "cat < /usr/x | tee /dev/stdin"),
        ("quoted", "echo pwned < /usr/x > /dev/'std'in"),
        ("nested", "bash -c 'echo pwned > /dev/stdin' < /usr/x"),
        ("nested-input", "bash -c 'cat < /usr/x' > /dev/stdin"),
        ("link", "echo pwned < lnkf > /dev/stdin"),
        ("cd", "cd /usr && echo pwned < f > /dev/stdin"),
    ];
    assert_rows(&rows, &scan, writes_usr);
    // An input file the scan can't spell out may be anywhere.
    let unknown = [("dynamic", "echo pwned < \"$f\" > /dev/stdin")];
    assert_rows(&unknown, &scan, unknown_cwd);
    // Without an input redirect the aliases are the tool's own pipes, and
    // without an alias an input redirect only reads.
    let reads = [
        ("operand", "cat /usr/x > /dev/stdout"),
        ("null", "cat < /usr/x > /dev/null"),
        ("plain", "cat < /usr/x > out"),
    ];
    assert_rows(&reads, &scan, reads_usr_x_only);
    assert_rows(&[("inside", "cat f > /dev/stdout")], &scan, reads_inside);
}

/// A path whose fixed text leads into a per-process folder leads wherever
/// the shell's own folders are, whatever the expansion gives:
/// `/proc/$$/cwd/..` climbs out of the shell's working folder.
#[test]
fn a_per_process_path_with_an_expansion_asks_for_the_exact_command() {
    let (_temp, project) = project();
    let scan = scanner(&project);
    let rows = [
        ("cwd", "echo x > /proc/$$/cwd/../sib/x"),
        ("root", "cat f > /proc/$BASHPID/root/usr/x"),
        ("braces", "echo x > /proc/${BASHPID}/cwd/x"),
        ("quoted", "echo x > \"/proc/$$/cwd/../x\""),
        ("dot", "echo x > /./proc/$$/cwd/../x"),
        ("fd", "echo x > /dev/fd/$n/x"),
        ("touch", "touch /proc/$$/cwd/../x"),
        ("read", "cat /proc/$$/root/usr/x"),
        // A later `..` can't climb back out, and a name the expansion
        // finishes may be `proc`.
        ("climb", "cat /dev/fd/../cwd/$x"),
        ("partial", "cat /proc$p/self/cwd/x"),
    ];
    assert_rows(&rows, &scan, unknown_cwd);
}

/// `find` reads its starting points after `--`, and `-fprint`, `-fprint0`,
/// `-fprintf` and `-fls` write the file their value names.
#[test]
fn find_reports_starting_points_after_dashes_and_the_files_it_prints_to() {
    let (_temp, project) = project();
    let scan = scanner(&project);
    let rows = [
        ("dashes", "find -- /usr -delete"),
        ("options-dashes", "find -H -- /usr -delete"),
        ("fprint", "find /usr -fprint /usr/x"),
        ("fls", "find /usr -fls /usr/y"),
        ("fprint0", "find /usr -fprint0 /usr/x"),
        ("fprintf", "find . -fprintf /usr/x %p"),
    ];
    assert_rows(&rows, &scan, writes_usr);
    assert_rows(
        &[("dynamic", "find . -fprint \"$out\"")],
        &scan,
        unknown_cwd,
    );
    let inside = [
        ("fprint", "find . -fprint out"),
        ("dashes", "find -- . -delete"),
    ];
    assert_rows(&inside, &scan, reads_inside);
}

/// `split`'s long options with a separate value don't shift its output
/// prefix, and `--filter` runs a shell command for each piece.
#[test]
fn split_reads_long_options_and_filter_commands() {
    let (_temp, project) = project();
    let scan = scanner(&project);
    let rows = [
        ("lines", "split --lines 10 f /usr/x"),
        ("bytes", "split --bytes 1K f /usr/x"),
        ("line-bytes", "split --line-bytes 1K f /usr/x"),
        ("number", "split --number 2 f /usr/x"),
        ("suffix-length", "split --suffix-length 3 f /usr/x"),
        ("additional", "split --additional-suffix .t f /usr/x"),
        ("separator", "split -l 10 --separator x f /usr/x"),
        ("abbreviated", "split --lin 10 f /usr/x"),
    ];
    assert_rows(&rows, &scan, writes_usr);
    let commands = [
        ("filter", "split --filter='rm -rf /usr/x' f"),
        ("filter-next", "split --filter 'cat > $FILE' f"),
        ("abbreviated", "split --fil=x f"),
        ("expansion", "split $opts f"),
    ];
    assert_rows(&commands, &scan, unreadable);
    assert_rows(&[("inside", "split --lines 10 f out")], &scan, reads_inside);
}

/// `patch`'s long options with a separate value are consumed with it, so
/// the file it changes is the first real operand, and an `--input` patch
/// file is never taken as written.
#[test]
fn patch_reads_long_options_with_values() {
    let (_temp, project) = project();
    let scan = scanner(&project);
    let rows = [
        ("strip", "patch --strip 1 /usr/x p"),
        ("fuzz", "patch --fuzz 3 /usr/x p"),
        ("suffix", "patch --backup --suffix .orig /usr/x p"),
        ("abbreviated", "patch --str 1 /usr/x p"),
    ];
    assert_rows(&rows, &scan, writes_usr);
    for line in ["patch --input /usr/p f", "patch --inp /usr/p f"] {
        let asks = scan(line);
        assert!(
            !targets(&asks).any(|target| target.path == Path::new("/usr/p")
                && target.operation == AccessOperation::Write),
            "{line}: {asks:?}"
        );
    }
}

/// `cpio -o` writes the archive `-F`/`--file` names; in copy-in mode the
/// archive is only read.
#[test]
fn cpio_copy_out_writes_its_archive_file() {
    let (_temp, project) = project();
    let scan = scanner(&project);
    let rows = [
        ("short", "cpio -o -F /usr/x < l"),
        ("bundle", "cpio -oF /usr/x < l"),
        ("long", "cpio --file=/usr/x -o < l"),
        ("long-next", "cpio -o --file /usr/x < l"),
        ("create", "cpio --create -F /usr/x < l"),
    ];
    assert_rows(&rows, &scan, writes_usr);
    assert_rows(&[("list", "cpio -it -F /usr/x")], &scan, reads_inside);
}

/// `wget -e` runs a wgetrc command, which may set the same outputs as
/// `-O`, `-P`, `-o` and `-a`; a config file may set anything.
#[test]
fn wget_commands_that_move_its_output_are_read() {
    let (_temp, project) = project();
    let scan = scanner(&project);
    let rows = [
        ("document", "wget -e output_document=/usr/x http://e"),
        ("prefix", "wget --execute dir_prefix=/usr http://e"),
        ("spelling", "wget -e outputdocument=/usr/x http://e"),
        ("dashes", "wget -e 'output-document = /usr/x' http://e"),
        ("case", "wget -e OUTPUT_DOCUMENT=/usr/x http://e"),
        ("attached", "wget --execute=logfile=/usr/log http://e"),
        ("bundle", "wget -qe append_output=/usr/x http://e"),
    ];
    assert_rows(&rows, &scan, writes_usr);
    let unknown = [
        ("config", "wget --config=rc http://e"),
        ("config-next", "wget --config rc http://e"),
        ("dynamic", "wget -e \"$cmd\" http://e"),
    ];
    assert_rows(&unknown, &scan, unknown_cwd);
    let inside = [
        ("robots", "wget -e robots=off http://e"),
        ("document", "wget -e output_document=out http://e"),
    ];
    assert_rows(&inside, &scan, reads_inside);
}

/// curl rewrites its HSTS and Alt-Svc caches, a config file may set its
/// outputs, and `%output{FILE}` sends write-out text to FILE.
#[test]
fn curl_caches_config_files_and_write_out_files_are_read() {
    let (_temp, project) = project();
    let scan = scanner(&project);
    let rows = [
        ("hsts", "curl --hsts /usr/x u"),
        ("alt-svc", "curl --alt-svc /usr/x u"),
    ];
    assert_rows(&rows, &scan, writes_usr);
    let unknown = [
        ("config", "curl -K cfg u"),
        ("config-long", "curl --config cfg u"),
        ("config-stdin", "curl -K - u"),
        ("write-out", "curl -w '%output{/usr/x}%{http_code}' u"),
        ("write-out-long", "curl --write-out '%output{>>/usr/x}' u"),
        ("write-out-file", "curl -w @fmt u"),
    ];
    assert_rows(&unknown, &scan, unknown_cwd);
    let inside = [
        ("write-out", "curl -w '%{http_code}' u"),
        ("output", "curl -o out u"),
    ];
    assert_rows(&inside, &scan, reads_inside);
}

/// A `perl` word that is only an expansion may be `-i` (or any switch), so
/// the files perl edits are unknown.
#[test]
fn perl_with_an_expansion_in_switch_position_is_unknown() {
    let (_temp, project) = project();
    let scan = scanner(&project);
    let rows = [
        ("bare", "perl $o -pe s/a/b/ /usr/x"),
        ("quoted", "perl \"$o\" -pe s/a/b/ /usr/x"),
    ];
    assert_rows(&rows, &scan, unknown_cwd);
}

/// BSD sed's `-l` takes no value, so it can't hide the `-i` after it.
#[test]
fn bsd_sed_line_buffering_does_not_hide_in_place_editing() {
    let (_temp, project) = project();
    let scan = scanner(&project);
    let rows = [
        ("separate", "sed -l -i '' -e s/a/b/ /usr/x"),
        ("bundle", "sed -li '' s/a/b/ /usr/x"),
    ];
    assert_rows(&rows, &scan, writes_usr);
}

/// Tools that write files the scan didn't read before: compressors that
/// replace their operands, `mktemp`, `gawk -i inplace`, `iconv -o`,
/// `openssl -out`, `uniq` and `xxd` output operands, and `csplit -f`.
#[test]
fn more_tools_report_the_files_they_write() {
    let (_temp, project) = project();
    let scan = scanner(&project);
    let rows = [
        ("gzip", "gzip /usr/x"),
        ("gunzip", "gunzip -f /usr/x.gz"),
        ("xz", "xz -T 2 /usr/x"),
        ("zstd", "zstd --rm /usr/x"),
        ("mktemp", "mktemp /usr/xXXXX"),
        ("mktemp-p", "mktemp -p /usr"),
        ("mktemp-tmpdir", "mktemp --tmpdir=/usr xXXXX"),
        ("gawk", "gawk -i inplace '{print}' /usr/x"),
        ("gawk-attached", "gawk -iinplace -e '{print}' /usr/x"),
        ("iconv", "iconv -f latin1 -t utf8 -o /usr/x f"),
        ("openssl", "openssl enc -in f -out /usr/x"),
        ("uniq", "uniq f /usr/x"),
        ("xxd", "xxd -r f /usr/x"),
        ("csplit", "csplit -f /usr/x f 2"),
    ];
    assert_rows(&rows, &scan, writes_usr);
    let inside = [
        ("gzip-stdout", "gzip -c /usr/x"),
        ("gzip", "gzip f"),
        ("gawk", "gawk '{print}' /usr/x"),
        ("uniq", "uniq /usr/x"),
        ("xxd", "xxd /usr/x"),
        ("mktemp", "mktemp"),
    ];
    assert_rows(&inside, &scan, reads_inside);
}

#[test]
fn zstd_explicit_outputs_keep_inputs_unless_removed() {
    let (_temp, project) = project();
    let scan = scanner(&project);
    let outside_writes = [
        ("default output", "zstd /usr/x"),
        ("remove input", "zstd --rm -o local.zst /usr/x"),
        ("abbreviated remove", "zstd --r -o local.zst /usr/x"),
        ("possible remove", "zstd -o local.zst \"$flags\" /usr/x"),
        ("outside file output", "zstd -o /usr/x.zst f"),
        ("outside folder output", "zstd --output-dir-flat /usr f"),
    ];
    assert_rows(&outside_writes, &scan, writes_usr);
    let inside_writes = [
        ("file output", "zstd -o local.zst /usr/x"),
        ("bundled output", "zstd -qo local.zst /usr/x"),
        ("flat output", "zstd --output-dir-flat out /usr/x"),
        ("mirror output", "zstd --output-dir-mirror out /usr/x"),
        ("abbreviated output", "zstd --output-dir-f out /usr/x"),
        ("remove after --", "zstd -o local.zst -- --rm /usr/x"),
    ];
    assert_rows(&inside_writes, &scan, |asks| {
        !unknown_cwd(asks)
            && !unreadable(asks)
            && targets(asks).all(|target| target.operation == AccessOperation::Read)
    });
}

/// A write target the scan can't spell out asks for the exact command,
/// whichever program names it; reads of such a target ask nothing more.
#[test]
fn a_write_target_with_an_expansion_asks_for_the_exact_command() {
    let (_temp, project) = project();
    let scan = scanner(&project);
    let rows = [
        ("sort-o", "sort -o \"$out\" f"),
        ("sort-output", "sort --output \"$out\" f"),
        ("sort-T", "sort -T \"$d\" f"),
        ("sort-assigned", "out=/usr/x; sort -o \"$out\" f"),
        ("sort-prefix", "sort -o \"/usr/$n\" f"),
        ("sort-split", "sort -o /usr/\"$n\" f"),
        ("rm", "rm \"$x\""),
        ("truncate", "truncate -s0 \"$x\""),
        ("cp", "cp f \"$x\""),
        ("redirect", "echo x > \"$x\""),
        ("redirect-bare", "echo x >> $x"),
        ("touch", "touch \"/usr/$n\""),
        ("rm-split", "rm /usr/\"$n\""),
        ("mkdir", "mkdir -p \"$d\""),
    ];
    assert_rows(&rows, &scan, unknown_cwd);
    let reads = [
        ("cat", "cat \"$x\""),
        ("input", "cat < \"$x\""),
        ("argument", "echo \"$x\" > out"),
    ];
    assert_rows(&reads, &scan, reads_inside);
}
