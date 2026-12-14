//! Outside writes the scan missed after the third scanner review: awk
//! programs read differently from the way awk reads them, descriptor
//! aliases hidden inside code a line runs, paths from input behind a
//! launcher, gawk's output options and indirect calls, writers whose
//! outputs sit next to an operand or in an option the tables skipped, and
//! descriptor numbers followed by an expansion. Also lines that asked
//! more than they needed to.
//!
//! `/usr` is the outside folder (see `scanner_review_one_tests`). No
//! command is run; the scan only reads the disk.

#![cfg(unix)]

use std::path::Path;

use super::review_twenty_four_tests::{reads_inside, unknown_cwd};
use super::scanner_review_one_tests::{assert_rows, project, targets, writes_usr};
use super::PermissionAsk;
use crate::access_policy::AccessOperation;

fn scanner(project: &Path) -> impl Fn(&str) -> Vec<PermissionAsk> + '_ {
    move |line: &str| super::scan::scan_with_project_root(line, project, project)
}

/// awk reads a `/` right after an `if`, `while` or `for` header as the
/// start of a regular expression, a `]` first in a bracket expression as
/// literal, `[:alpha:]` inside one as a class, and `getline / 1` as a
/// division, and a comment doesn't end the statement it follows. Read any
/// other way, a `#` or `"` in the program can hide a `print >` redirect.
/// What the scan can't settle (a `"` inside a regular expression, a string
/// or regular expression that doesn't end, a bracket without its opener)
/// asks for the exact command.
#[test]
fn awk_programs_are_read_the_way_awk_reads_them() {
    let (_temp, project) = project();
    let scan = scanner(&project);
    let rows = [
        (
            "if-header",
            "awk 'BEGIN { if (1) /#/; print > \"/usr/x\" }'",
        ),
        (
            "while-header",
            "awk 'BEGIN { while (0) /#/; print > \"/usr/x\" }'",
        ),
        (
            "for-header",
            "awk 'BEGIN { for (;0;) /#/; print > \"/usr/x\" }'",
        ),
        (
            "for-in-header",
            "awk 'BEGIN { for (k in a) /#/; print > \"/usr/x\" }'",
        ),
        ("literal-bracket", "awk '/[]/]#/ { print > \"/usr/x\" }' f"),
        ("negated-bracket", "awk '/[^]/]#/ { print > \"/usr/x\" }' f"),
        ("class", "awk '/[[:alpha:]/]#/ { print > \"/usr/x\" }' f"),
        ("getline", "awk 'BEGIN { getline / 1; print > \"/usr/x\" }'"),
        (
            "comment-after-comma",
            "awk 'BEGIN { print \"a\", # c\n\"b\" > \"/usr/x\" }'",
        ),
        // The shapes the review ran, with a `"` that opened a false string.
        (
            "if-quote",
            "awk 'BEGIN { if (1) /\"/; print > \"/usr/x\" }'",
        ),
        ("bracket-quote", "awk '/[]/]\"/ { print > \"/usr/x\" }' f"),
        // What the scan can't settle.
        ("quote-in-regex", "awk '/\"/ {print}' f"),
        ("unterminated-string", "awk 'BEGIN { print \"a }' f"),
        ("unterminated-regex", "awk '/a {print}' f"),
        ("unclosed-bracket", "awk '/[a/ {print}' f"),
        ("stray-parenthesis", "awk '{print $1)}' f"),
    ];
    assert_rows(&rows, &scan, unknown_cwd);
    let inside = [
        ("header-division", "awk '{ if (NF) n = $1 / 2 }' f"),
        ("subscript-division", "awk '{ x = a[1] / 2 }' f"),
        ("literal-bracket", "awk '/[]a]/ {print}' f"),
        ("class", "awk '/[[:digit:]]+/ {print}' f"),
        ("comment-regex", "awk '/^#/ {next} {print}' f"),
        (
            "getline-file",
            "awk 'BEGIN { while ((getline l < \"f\") > 0) n++ }'",
        ),
        ("if-print", "awk '{ if ($1 > 0) print }' f"),
    ];
    assert_rows(&inside, &scan, reads_inside);
}

/// The line reads `/usr/x` and writes nothing outside (it may read other
/// places too).
fn reads_usr_x_only(asks: &[PermissionAsk]) -> bool {
    targets(asks).any(|target| target.path == Path::new("/usr/x"))
        && targets(asks).all(|target| target.operation == AccessOperation::Read)
}

/// Code a line runs is text inside one of its words, so quotes and
/// backslashes inside that code hide a descriptor alias from the words the
/// line decodes. A line that runs code counts every input redirect as
/// written when its text names anything under `/dev/` without its quotes.
#[test]
fn an_alias_quoted_inside_code_the_line_runs_still_counts() {
    let (_temp, project) = project();
    let scan = scanner(&project);
    let rows = [
        (
            "double-quotes",
            "bash -c 'echo x > /dev/std\"in\"' < /usr/x",
        ),
        ("single-quotes", "sh -c \"echo x > /dev/std'in'\" < /usr/x"),
        ("backslash", "bash -c 'echo x > /dev/st\\din' < /usr/x"),
        ("env", "env bash -c 'echo x > /dev/std\"in\"' < /usr/x"),
        (
            "xargs",
            "xargs -a list sh -c 'echo x > /dev/std\"in\"' < /usr/x",
        ),
        (
            "find-exec",
            "find f -exec sh -c 'echo x > /dev/std\"in\"' \\; < /usr/x",
        ),
    ];
    assert_rows(&rows, &scan, writes_usr);
    assert_rows(
        &[("no-alias", "bash -c 'echo x' < /usr/x")],
        &scan,
        reads_usr_x_only,
    );
}

/// `xargs` and `parallel` add the paths they read from input to the end of
/// the command they run, and a launcher in front of a writer passes that
/// end on to it.
#[test]
fn paths_from_input_reach_a_writer_behind_a_launcher() {
    let (_temp, project) = project();
    let scan = scanner(&project);
    let rows = [
        ("env", "xargs env rm < l"),
        ("env-option", "xargs env -i rm < l"),
        ("nice", "xargs nice rm < l"),
        ("nice-value", "xargs nice -n 5 rm < l"),
        ("timeout", "xargs timeout 5 rm < l"),
        ("nohup", "xargs nohup rm < l"),
        ("command", "xargs command rm < l"),
        ("stdbuf", "xargs stdbuf -o0 rm < l"),
        ("replace", "xargs -I{} env rm {} < l"),
        ("gzip", "xargs nohup gzip < l"),
        ("find", "find /usr -name x | xargs nice rm"),
        ("parallel", "parallel env rm < l"),
    ];
    assert_rows(&rows, &scan, unknown_cwd);
    let inside = [
        ("grep", "xargs env grep -l foo < l"),
        ("wc", "xargs nice wc -l < l"),
    ];
    assert_rows(&inside, &scan, reads_inside);
}

/// gawk's `-d`, `-p` and `-o` with an attached value, and their long
/// forms with `=` (any prefix of the name, or after `-W`), write the file
/// they name. Without a value gawk writes a default name in the working
/// folder.
#[test]
fn gawk_dump_profile_and_pretty_print_files_are_written() {
    let (_temp, project) = project();
    let scan = scanner(&project);
    let rows = [
        ("dump", "gawk -d/usr/x 'BEGIN{}'"),
        ("dump-long", "gawk --dump-variables=/usr/x 'BEGIN{}'"),
        ("dump-prefix", "gawk --dump=/usr/x 'BEGIN{}'"),
        ("profile", "gawk -p/usr/x 'BEGIN{}'"),
        ("profile-long", "gawk --profile=/usr/x 'BEGIN{}'"),
        ("pretty", "gawk -o/usr/x 'BEGIN{}'"),
        ("pretty-long", "gawk --pretty-print=/usr/x 'BEGIN{}'"),
        ("cluster", "gawk -nd/usr/x 'BEGIN{}'"),
        ("w-option", "gawk -W profile=/usr/x 'BEGIN{}'"),
    ];
    assert_rows(&rows, &scan, writes_usr);
    let inside = [
        ("default-dump", "gawk -d 'BEGIN{}'"),
        ("default-profile", "gawk --profile 'BEGIN{}' f"),
        ("inside", "gawk -o./pretty.awk 'BEGIN{}'"),
    ];
    assert_rows(&inside, &scan, reads_inside);
}

/// gawk calls the function a variable names with `@name(…)`, built-ins
/// such as `system` included, so the program may run any command. Any `@`
/// that isn't a typed regular expression or a directive counts.
#[test]
fn gawk_indirect_calls_ask_for_the_exact_command() {
    let (_temp, project) = project();
    let scan = scanner(&project);
    let rows = [
        (
            "system",
            "gawk 'BEGIN { f = \"system\"; @f(\"touch /usr/x\") }'",
        ),
        ("blank", "gawk 'BEGIN { @f (\"touch /usr/x\") }'"),
        ("namespace", "gawk 'BEGIN { @ns::f(\"x\") }'"),
        ("subscript", "gawk 'BEGIN { @a[1](\"x\") }'"),
        ("field", "gawk '{ @$1(\"x\") }' f"),
        ("spaced", "gawk 'BEGIN { @ f(\"x\") }'"),
    ];
    assert_rows(&rows, &scan, unknown_cwd);
    let inside = [
        ("typed-regex", "gawk '$0 ~ @/a|b/ {print}' f"),
        ("namespace-directive", "gawk '@namespace \"x\"; {print}' f"),
    ];
    assert_rows(&inside, &scan, reads_inside);
}

/// Writers whose output sits next to an operand or in an option the tables
/// skipped: ar's extraction folder, ssh-keygen's certificates, signatures
/// and known_hosts, lz4's legacy-format `-l`, gpg without `-o`, hdiutil's
/// other image verbs, `plutil -create`, sips without `--out` and openssl's
/// `-msgfile`.
#[test]
fn writers_report_outputs_next_to_operands_and_in_skipped_options() {
    let (_temp, project) = project();
    let scan = scanner(&project);
    let rows = [
        ("ar-output", "ar x --output=/usr/d lib.a"),
        ("ar-output-first", "ar --output /usr/d x lib.a"),
        ("ar-output-dash", "ar -x --output=/usr/d lib.a"),
        ("ar-output-prefix", "ar x --out=/usr/d lib.a"),
        (
            "ssh-keygen-certificate",
            "ssh-keygen -s key -I id /usr/x.pub",
        ),
        (
            "ssh-keygen-sign",
            "ssh-keygen -Y sign -f key -n file /usr/x",
        ),
        ("lz4-legacy", "lz4 -l /usr/x"),
        ("lz4-legacy-output", "lz4 -l f /usr/x"),
        ("gpg-symmetric", "gpg -c /usr/x"),
        ("gpg-detach", "gpg --detach-sign /usr/x"),
        ("gpg-default", "gpg /usr/x.gpg"),
        ("gpg-recipient", "gpg --homedir h -e -r a /usr/x"),
        ("hdiutil-makehybrid", "hdiutil makehybrid -o /usr/x.iso d"),
        ("hdiutil-compact", "hdiutil compact /usr/x.dmg"),
        ("hdiutil-resize", "hdiutil resize -size 10g /usr/x.dmg"),
        ("plutil-create", "plutil -create xml1 /usr/x.plist"),
        ("sips-in-place", "sips -Z 100 /usr/x.png"),
        (
            "openssl-msgfile",
            "openssl s_client -connect h:443 -msgfile /usr/x",
        ),
    ];
    assert_rows(&rows, &scan, writes_usr);
    let unknown = [
        ("ssh-keygen-remove", "ssh-keygen -R host"),
        ("ssh-keygen-hash", "ssh-keygen -H"),
    ];
    assert_rows(&unknown, &scan, unknown_cwd);
    let inside = [
        ("ar-extract", "ar x lib.a"),
        (
            "ssh-keygen-verify",
            "ssh-keygen -Y verify -f a -I i -n file -s /usr/x.sig",
        ),
        ("lz4-list", "lz4 --list /usr/x"),
        ("gpg-verify", "gpg --verify /usr/x.sig"),
        ("gpg-decrypt", "gpg -d /usr/x.gpg"),
        ("gpg-list", "gpg --list-keys"),
        ("sips-get", "sips -g pixelWidth /usr/x.png"),
        ("hdiutil-inside", "hdiutil compact x.dmg"),
    ];
    assert_rows(&inside, &scan, reads_inside);
}

#[test]
fn sips_writes_images_or_explicit_outputs_but_not_option_inputs() {
    let (_temp, project) = project();
    // Point the relative output outside the project so the scanner can report
    // its write separately from a write to the input image.
    std::os::unix::fs::symlink("/usr/out.png", project.join("out.png")).unwrap();
    let scan = scanner(&project);
    let inside = [
        ("match-profile", "sips --matchTo /usr/p.icc image.png"),
        ("embed-profile", "sips -e /usr/p.icc image.png"),
        ("embed-if-none", "sips -E /usr/p.icc image.png"),
        ("match-with-intent", "sips -M /usr/p.icc relative image.png"),
        ("script-file", "sips -j /usr/script.js image.png"),
        ("get-property", "sips -g pixelWidth /usr/x.png"),
        ("one-line", "sips -1 /usr/x.png"),
        (
            "extract-to-project",
            "sips --extractProfile p.icc /usr/x.png",
        ),
    ];
    assert_rows(&inside, &scan, reads_inside);

    let outside = [
        ("resample-in-place", "sips -Z 100 /usr/x.png", "/usr/x.png"),
        (
            "match-in-place",
            "sips '--matchTo' /usr/p.icc /usr/x.png",
            "/usr/x.png",
        ),
        (
            "property-value",
            "sips -s description /usr/metadata /usr/x.png",
            "/usr/x.png",
        ),
        ("rotate-negative", "sips -r -90 /usr/x.png", "/usr/x.png"),
        (
            "extract-profile",
            "sips -x /usr/p.icc image.png",
            "/usr/p.icc",
        ),
        (
            "extract-tag",
            "sips -X desc /usr/tag /usr/p.icc",
            "/usr/tag",
        ),
        (
            "out-through-symlink",
            "sips -Z 100 /usr/x.png --out out.png",
            "/usr/out.png",
        ),
    ];
    for (name, line, expected) in outside {
        assert_rows(&[(name, line)], &scan, |asks| {
            !unknown_cwd(asks)
                && targets(asks)
                    .filter(|target| target.operation == AccessOperation::Write)
                    .map(|target| target.path.as_path())
                    .eq([Path::new(expected)])
        });
    }

    let unknown = [
        ("unknown-option", "sips --unknown /usr/x.png --out out.png"),
        ("unknown-value", "sips -M \"$profile\" relative image.png"),
        ("dynamic-output", "sips -Z 100 /usr/x.png -o \"$out\""),
        ("missing-value", "sips /usr/x.png --out"),
    ];
    assert_rows(&unknown, &scan, unknown_cwd);
}

/// An option the scan can't read doesn't drop the writes it can see: `sips
/// -Z "$size" /usr/image.png` still edits `/usr/image.png` in place. Each
/// line asks for the exact command and to write the literal target (an
/// operand's folder for `ssh-keygen -Y`, the `-p` file for gawk); the sips
/// fallback may also report extra option values as writes.
#[test]
fn unknown_options_keep_the_literal_write_targets() {
    let (_temp, project) = project();
    let scan = scanner(&project);
    let rows = [
        (
            "sips-expanded-value",
            "sips -Z \"$size\" /usr/image.png",
            "/usr/image.png",
        ),
        (
            "sips-unknown-option",
            "sips --frobnicate /usr/image.png",
            "/usr/image.png",
        ),
        (
            "sips-missing-value",
            "sips /usr/image.png --out",
            "/usr/image.png",
        ),
        (
            "ssh-keygen-unknown-mode",
            "ssh-keygen -Y \"$mode\" -f key /usr/x.pub",
            "/usr",
        ),
        (
            "awk-output-before-unknown",
            "gawk -p/usr/x \"$opts\" '{print}'",
            "/usr/x",
        ),
    ];
    for (name, line, expected) in rows {
        assert_rows(&[(name, line)], &scan, |asks| {
            unknown_cwd(asks)
                && targets(asks)
                    .filter(|target| target.operation == AccessOperation::Write)
                    .map(|target| target.path.as_path())
                    .eq([Path::new(expected)])
        });
    }
}

#[test]
fn unknown_effect_awk_keeps_in_place_write_targets() {
    let (_temp, project) = project();
    let scan = scanner(&project);
    let rows = [
        (
            "in-place-and-output",
            "gawk -i inplace '{print > \"out\"}' /usr/x",
        ),
        (
            "include-and-output",
            "gawk '@include \"inplace\"\n{print > \"out\"}' /usr/x",
        ),
        (
            "source-and-library",
            "gawk -i other.awk -e '@include \"inplace\"' /usr/x",
        ),
        ("script-file", "gawk -i inplace -f local.awk /usr/x"),
    ];
    assert_rows(&rows, &scan, |asks| unknown_cwd(asks) && writes_usr(asks));
}

#[test]
fn unknown_effect_cpio_keeps_known_output_targets() {
    let (_temp, project) = project();
    let scan = scanner(&project);
    let rows = [
        ("extract-directory", "cpio -i -D /usr/x"),
        (
            "archive-with-option-expansion",
            "cpio -o -O /usr/x --quiet\"$option\"",
        ),
    ];
    assert_rows(&rows, &scan, |asks| unknown_cwd(asks) && writes_usr(asks));
}

/// Lines that asked more than they needed to: awk printing to its own
/// standard error or output, `@include` and `@load` text that isn't a
/// directive at a statement's start, and ssh-keygen's export and import,
/// which only print.
#[test]
fn awk_own_output_and_directive_lookalikes_ask_nothing_more() {
    let (_temp, project) = project();
    let scan = scanner(&project);
    let inside = [
        ("stderr", "awk '{ print $1 > \"/dev/stderr\" }' f"),
        (
            "stdout",
            "awk '{ printf \"%s\\n\", $1 >> \"/dev/stdout\"; next }' f",
        ),
        ("include-regex", "awk '/@include/ {print}' f"),
        ("load-regex", "awk '/@loadbalancer/' f"),
        ("load-string", "awk '{ s = \"@load x\" }' f"),
        (
            "include-comment",
            "awk '{print} # @include \"inplace\"' /usr/x",
        ),
        ("ssh-keygen-export", "ssh-keygen -e -f /usr/x.pub"),
        ("ssh-keygen-import", "ssh-keygen -i -f /usr/x.pub"),
    ];
    assert_rows(&inside, &scan, reads_inside);
    let rows = [
        ("other-device", "awk '{ print > \"/dev/stderr2\" }' f"),
        ("joined", "awk '{ print > \"/dev/stderr\" x }' f"),
        ("load-after-rule", "gawk 'BEGIN{}\n@load \"filefuncs\"' f"),
    ];
    assert_rows(&rows, &scan, unknown_cwd);
    // The awk's own standard error reopens the file a `2<` redirect opened.
    assert_rows(
        &[(
            "stderr-input",
            "awk '{ print > \"/dev/stderr\" }' f 2< /usr/x",
        )],
        &scan,
        writes_usr,
    );
}

/// GNU strip's long output option `--output-file` (or a prefix that
/// selects it) names the file it writes, so the input stays a read. GNU
/// strip rejects `--output` as ambiguous with `--output-target` and writes
/// nothing; reading it as the output over-asks for its value but never
/// counts the input as rewritten.
/// objcopy has no output option: its second operand is the output, and
/// `--output` abbreviates `--output-target` there.
#[test]
fn strip_and_objcopy_long_output_options_leave_the_input_alone() {
    let (_temp, project) = project();
    let scan = scanner(&project);
    let inside = [
        ("strip-output", "strip --output local.o /usr/x"),
        ("strip-output-file", "strip --output-file=local.o /usr/x"),
        ("strip-prefix", "strip --out local.o /usr/x"),
        ("objcopy-output", "objcopy -O binary /usr/x out.bin"),
        ("objcopy-target", "objcopy --output binary /usr/x out.bin"),
    ];
    assert_rows(&inside, &scan, reads_inside);
    let rows = [
        ("strip-output-outside", "strip --output-file=/usr/x f"),
        ("strip-target", "strip --output-target elf64-x86-64 /usr/x"),
        ("objcopy-outside", "objcopy --output binary f /usr/x"),
    ];
    assert_rows(&rows, &scan, writes_usr);
}

/// A descriptor number followed by an expansion or a pattern
/// (`/dev/fd/3$n`) may name any descriptor, so every input redirect counts
/// as written; a number that ends the word names only its own.
#[test]
fn a_descriptor_number_followed_by_more_text_may_name_any_descriptor() {
    let (_temp, project) = project();
    let scan = scanner(&project);
    let rows = [
        ("expansion", "cat 4< /usr/x > /dev/fd/3$n"),
        ("quoted-number", "cat 4< /usr/x > \"/dev/fd/3\"$n"),
        ("quoted-expansion", "cat 4< /usr/x > /dev/fd/3\"$n\""),
        ("pattern", "cat 4< /usr/x > /dev/fd/3*"),
        ("command", "cat 4< /usr/x > /dev/fd/3$(echo 4)"),
    ];
    assert_rows(&rows, &scan, writes_usr);
    let reads = [
        ("other-number", "cat 4< /usr/x > /dev/fd/3"),
        ("quoted", "cat 4< /usr/x > \"/dev/fd/3\""),
        ("separator", "cat 4< /usr/x > /dev/fd/3; true"),
    ];
    assert_rows(&reads, &scan, reads_usr_x_only);
}
