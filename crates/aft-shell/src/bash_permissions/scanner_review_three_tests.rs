//! Outside writes the scan missed after the second scanner review: sed's
//! own `w` commands, awk programs that redirect or run commands, `flock`'s
//! lock file, compressor options that hide or list the files they replace,
//! commands `xargs` runs on paths it reads from input, gawk's other ways to
//! edit in place, BSD `mktemp -t`, Apple's `patch`, abbreviated `cpio`
//! modes, and outputs and writers that were not modelled. Also lines that
//! asked about an input file through a descriptor alias that can't reach it.
//!
//! `/usr` is the outside folder (see `scanner_review_one_tests`). No
//! command is run; the scan only reads the disk.

#![cfg(unix)]

use std::path::Path;

use super::redirect_args_tests::unreadable;
use super::review_twenty_four_tests::{reads_inside, unknown_cwd};
use super::scanner_review_one_tests::{assert_rows, project, targets, writes_usr};
use super::PermissionAsk;
use crate::access_policy::AccessOperation;

fn scanner(project: &Path) -> impl Fn(&str) -> Vec<PermissionAsk> + '_ {
    move |line: &str| super::scan::scan_with_project_root(line, project, project)
}

/// sed opens the file a `w` or `W` command names while it reads the
/// script, wherever the command sits: after an address or `!`, in a block,
/// after `;` or a newline, with or without a blank before the name.
#[test]
fn sed_write_commands_report_their_files() {
    let (_temp, project) = project();
    let scan = scanner(&project);
    let rows = [
        ("plain", "sed -n 'w /usr/x' f"),
        ("no-blank", "sed '1w/usr/x' f"),
        ("regex-address", "sed -n '/a/w /usr/x' f"),
        ("last-line", "sed -e '$W /usr/x' f"),
        ("negated", "sed -n '/a/!w /usr/x' f"),
        ("block", "sed -n '1{\nw /usr/x\n}' f"),
        ("after-semicolon", "sed -n 'p;w /usr/x' f"),
        ("second-expression", "sed -n -e p -e 'w /usr/x' f"),
        ("long-expression", "sed --expression='w /usr/x' f"),
        ("attached-expression", "sed -n '-ew /usr/x' f"),
        ("in-place", "sed -i -e 'w /usr/x' f"),
    ];
    assert_rows(&rows, &scan, writes_usr);
    // A name that runs into a separator, or a script the scan can't spell
    // out, can't be placed.
    let unknown = [
        ("substitute-flag", "sed 's/a/b/w /usr/x' f"),
        ("separator", "sed -n 'w /usr/x; p' f"),
        ("expansion", "sed -n \"w $out\" f"),
    ];
    assert_rows(&unknown, &scan, unreadable);
    let inside = [
        ("inside", "sed -n 'w out' f"),
        ("print", "sed -n p f"),
        ("letter-in-regex", "sed 's/w/x/' f"),
        ("own-output", "sed -n 'w /dev/stdout' f"),
    ];
    assert_rows(&inside, &scan, reads_inside);
}

/// An awk program that redirects `print`, pipes or calls `system()` may
/// write anywhere, and so may one read from a file, so the line asks for
/// the exact command. A program that only reads asks nothing more.
#[test]
fn awk_programs_that_write_or_run_commands_ask_for_the_exact_command() {
    let (_temp, project) = project();
    let scan = scanner(&project);
    let rows = [
        ("print", "awk '{print > \"/usr/x\"}' f"),
        ("computed", "awk -F: '{print > \"out\" $1}' f"),
        ("append", "mawk '{print >> \"/usr/x\"}' f"),
        ("printf", "gawk '{printf \"%s\\n\", $1 > \"/usr/x\"}' f"),
        ("pipe", "awk '{print | \"cat > /usr/x\"}' f"),
        ("getline-pipe", "awk 'BEGIN{\"date\" | getline d}'"),
        ("system", "awk 'BEGIN{system(\"rm /usr/x\")}'"),
        ("source", "gawk -e 'BEGIN{system(\"rm /usr/x\")}' f"),
        ("file", "awk -f prog.awk f"),
        ("file-long", "gawk --file=prog.awk /usr/x"),
        ("file-attached", "awk -fprog.awk f"),
        ("dynamic", "awk \"$prog\" f"),
        ("expansion", "awk \"{print \\$$n}\" f"),
    ];
    assert_rows(&rows, &scan, unknown_cwd);
    let inside = [
        ("fields", "awk '{print $1}' f"),
        ("comparison", "awk '$1 > 5 {print}' f"),
        ("bracketed", "awk '{print ($1 > 5)}' f"),
        ("alternation", "awk '/a|b/ {print}' f"),
        ("assign", "awk -v n=1 -F, '{print $n}' f"),
    ];
    assert_rows(&inside, &scan, reads_inside);
}

/// gawk edits its operands in place when `-i` names the in-place library
/// by a path, or when the program includes it; any other included library
/// or loaded extension is code the scan can't see.
#[test]
fn gawk_in_place_editing_is_found_in_every_spelling() {
    let (_temp, project) = project();
    let scan = scanner(&project);
    let rows = [
        (
            "library-path",
            "gawk -i /usr/share/awk/inplace.awk '{sub(/a/,\"b\")} 1' /usr/x",
        ),
        (
            "path",
            "gawk -i /usr/share/awk/inplace '{sub(/a/,\"b\")} 1' /usr/x",
        ),
        (
            "include",
            "awk '@include \"inplace\"; {sub(/a/,\"b\")} 1' /usr/x",
        ),
        (
            "include-source",
            "gawk -e '@include \"inplace\"' -e '{sub(/a/,\"b\")} 1' /usr/x",
        ),
        ("held", "gawk -v x=1 -i inplace '{print}' /usr/x"),
    ];
    assert_rows(&rows, &scan, writes_usr);
    let unknown = [
        ("library", "gawk -i lib.awk '{print}' f"),
        ("include-library", "gawk '@include \"lib\"; {print}' f"),
        ("load", "gawk '@load \"filefuncs\"; {print}' f"),
        ("load-option", "gawk -l filefuncs '{print}' f"),
    ];
    assert_rows(&unknown, &scan, unknown_cwd);
}

/// flock creates its lock file when it is missing and hands it to the
/// command, which can write it through `/dev/fd/N`. A descriptor number
/// locks a file the shell already opened.
#[test]
fn flock_reports_its_lock_file_as_written() {
    let (_temp, project) = project();
    let scan = scanner(&project);
    let rows = [
        ("command", "flock /usr/x -c 'echo pwned > /dev/fd/3'"),
        ("argv", "flock /usr/x sh -c 'echo pwned > /dev/fd/3'"),
        ("create", "flock /usr/newfile true"),
        ("options", "flock -n -w 5 /usr/x true"),
        ("long-value", "flock --timeout 5 /usr/x true"),
        ("dashes", "flock -- /usr/x true"),
    ];
    assert_rows(&rows, &scan, writes_usr);
    let inside = [
        ("descriptor", "flock 9"),
        ("descriptor-option", "flock -n 9"),
        ("inside", "flock lock make"),
    ];
    assert_rows(&inside, &scan, reads_inside);
}

/// A compressor leaves its files alone only for a real `-c`, `-t` or `-l`
/// option: not an option's value (`-S -c` sets the suffix) and not a file
/// named after `--`. A list of files to compress can't be read.
#[test]
fn compressor_options_are_read_in_the_walk_that_finds_operands() {
    let (_temp, project) = project();
    let scan = scanner(&project);
    let rows = [
        ("suffix-c", "gzip -S -c /usr/x"),
        ("suffix-t", "gzip -S -t /usr/x"),
        ("long-suffix", "xz --suffix -c /usr/x"),
        ("after-dashes", "gzip -- /usr/x -c"),
        ("file-named-c", "gzip -- -c /usr/x"),
    ];
    assert_rows(&rows, &scan, writes_usr);
    let unknown = [
        ("files", "xz --files=l"),
        ("files0", "xz --files0=l"),
        ("files-stdin", "unxz --files"),
        ("abbreviated", "xz --fil=l"),
        ("filelist", "zstd --filelist=l"),
        ("filelist-next", "zstd --filelist l"),
        ("filelist-abbreviated", "zstd --filel l"),
    ];
    assert_rows(&unknown, &scan, unknown_cwd);
    let inside = [
        ("stdout", "gzip -c /usr/x"),
        ("test", "gzip -tv /usr/x"),
        ("list", "xz -l /usr/x"),
        ("stdout-after-suffix", "gzip -S .z -c /usr/x"),
    ];
    assert_rows(&inside, &scan, reads_inside);
}

/// `xargs` and `parallel` add the paths they read from input to the
/// command they run. When that command writes those paths, the line asks
/// for the exact command, unless every path it writes is written out.
#[test]
fn commands_run_on_paths_from_input_ask_when_they_write_them() {
    let (_temp, project) = project();
    let scan = scanner(&project);
    let rows = [
        ("echo", "echo /usr/x | xargs rm"),
        ("find", "find /usr -name x | xargs rm -f"),
        ("null", "find /usr -name x -print0 | xargs -0 rm"),
        ("arg-file", "xargs -a l rm"),
        ("replace", "xargs -I{} cp f {} < l"),
        ("touch", "xargs touch < l"),
        ("chmod", "xargs chmod +x < l"),
        ("gzip", "xargs gzip < l"),
        ("parallel", "ls | parallel rm"),
        ("parallel-quote", "ls | parallel -q rm"),
    ];
    assert_rows(&rows, &scan, unknown_cwd);
    let inside = [
        ("grep", "find . -name '*.rs' | xargs grep -l foo"),
        ("wc", "xargs wc -l < l"),
        ("cat", "xargs cat < l"),
        ("copy-source", "xargs iconv -o out < l"),
        ("find-exec", "find . -name x -exec rm {} +"),
        ("parallel", "ls | parallel echo"),
    ];
    assert_rows(&inside, &scan, reads_inside);
    assert_rows(
        &[("literal-output", "xargs iconv -o /usr/x < l")],
        &scan,
        |asks| writes_usr(asks) && !unknown_cwd(asks),
    );
}

/// BSD `mktemp -t PREFIX TEMPLATE` makes a temp-folder file and every
/// template operand too; the word `-t` takes is a prefix (or GNU's
/// template in the temp folder).
#[test]
fn mktemp_with_a_prefix_still_reports_its_templates() {
    let (_temp, project) = project();
    let scan = scanner(&project);
    let rows = [
        ("prefix", "mktemp -t x /usr/aftXXXX"),
        ("folder", "mktemp -d -t x /usr/aftXXXX"),
        ("cluster", "mktemp -dt x /usr/aftXXXX"),
        ("two-templates", "mktemp aXXXX /usr/aftXXXX"),
    ];
    assert_rows(&rows, &scan, writes_usr);
    let inside = [
        ("temp", "mktemp -t foo.XXXX"),
        ("temp-folder", "mktemp -d -t foo.XXXX"),
        ("prefix-only", "mktemp -t /usr/aftXXXX"),
        ("template", "mktemp aXXXX"),
    ];
    assert_rows(&inside, &scan, reads_inside);
}

/// Without a file operand, patch writes the files the diff names. Apple's
/// patch follows `..` in those names, so on macOS the line asks for the
/// exact command; GNU patch refuses them.
#[test]
fn patch_without_a_file_operand_asks_on_macos() {
    let (_temp, project) = project();
    let scan = scanner(&project);
    let rows = [
        ("input", "patch -p1 -i fix.diff"),
        ("stdin", "patch -p0 < q.diff"),
    ];
    if cfg!(target_os = "macos") {
        assert_rows(&rows, &scan, unknown_cwd);
    } else {
        assert_rows(&rows, &scan, reads_inside);
    }
    assert_rows(&[("file", "patch f fix.diff")], &scan, reads_inside);
}

/// cpio takes any unique abbreviation of its mode options.
#[test]
fn cpio_modes_are_read_from_abbreviations() {
    let (_temp, project) = project();
    let scan = scanner(&project);
    let rows = [
        ("pass", "cpio --pass /usr < l"),
        ("create", "cpio --cre -F /usr/x < l"),
    ];
    assert_rows(&rows, &scan, writes_usr);
    assert_rows(&[("extract", "cpio --extr < a.cpio")], &scan, unknown_cwd);
    assert_rows(
        &[("relative", "cpio --extr --no-abs < a.cpio")],
        &scan,
        reads_inside,
    );
}

/// Outputs the tool tables missed: wget's cookie, WARC, HSTS and rejected
/// logs, openssl's seed, serial, session and OCSP files, curl's TLS session
/// cache, and compressors that replace their operands.
#[test]
fn more_tool_outputs_are_reported() {
    let (_temp, project) = project();
    let scan = scanner(&project);
    let rows = [
        ("wget-cookies", "wget --save-cookies /usr/x http://e"),
        ("wget-warc", "wget --warc-file=/usr/x http://e"),
        ("wget-hsts", "wget --hsts-file=/usr/x http://e"),
        ("wget-rejected", "wget --rejected-log=/usr/x http://e"),
        ("wget-e-cookies", "wget -e save_cookies=/usr/x http://e"),
        ("wget-e-warc", "wget -e warc_file=/usr/x http://e"),
        ("wget-e-hsts", "wget -e hsts_file=/usr/x http://e"),
        ("wget-e-rejected", "wget -e rejected_log=/usr/x http://e"),
        ("openssl-writerand", "openssl rand -writerand /usr/x 16"),
        (
            "openssl-createserial",
            "openssl x509 -req -in r -CA /usr/ca.pem -CAkey k -CAcreateserial -out c",
        ),
        (
            "openssl-serial",
            "openssl x509 -req -in r -CAserial /usr/x -out c",
        ),
        ("openssl-session", "openssl s_client -sess_out /usr/x"),
        ("openssl-keylog", "openssl s_client -keylogfile /usr/x"),
        ("openssl-outdir", "openssl ca -outdir /usr -in r"),
        (
            "openssl-ocsp",
            "openssl ocsp -respout /usr/x -reqout /usr/y",
        ),
        ("curl-sessions", "curl --ssl-sessions /usr/x u"),
        ("zstdmt", "zstdmt /usr/x"),
        ("compress", "compress /usr/x"),
        ("uncompress", "uncompress /usr/x.Z"),
        ("lz4", "lz4 f /usr/x"),
        ("pigz", "pigz -p 4 /usr/x"),
    ];
    assert_rows(&rows, &scan, writes_usr);
    let inside = [
        (
            "openssl-ca-with-explicit-serial",
            "openssl x509 -req -in r -CA /usr/ca.pem -set_serial 1 -out c",
        ),
        ("pigz-stdout", "pigz -c /usr/x"),
        ("lz4-inside", "lz4 f out.lz4"),
    ];
    assert_rows(&inside, &scan, reads_inside);
}

/// Common writers that weren't modelled report the files they write.
#[test]
fn common_writers_report_the_files_they_write() {
    let (_temp, project) = project();
    let scan = scanner(&project);
    let rows = [
        ("shuf", "shuf -o /usr/x -e a b"),
        ("ssh-keygen", "ssh-keygen -t ed25519 -N '' -f /usr/k"),
        ("ssh-keygen-remove", "ssh-keygen -R h -f /usr/kh"),
        ("gpg", "gpg -o /usr/x -d f"),
        ("gpg-long", "gpg --output /usr/x --encrypt f"),
        ("base64", "base64 -i f -o /usr/x"),
        ("plutil-output", "plutil -convert xml1 -o /usr/x f"),
        ("plutil-convert", "plutil -convert xml1 /usr/x"),
        ("plutil-replace", "plutil -replace k -string v /usr/x"),
        ("ditto", "ditto f /usr/x"),
        ("sqlite3", "sqlite3 /usr/db 'select 1'"),
        ("sqlite3-option", "sqlite3 -cmd '.mode csv' /usr/db"),
        ("sqlite3-uri", "sqlite3 'file:/usr/db?cache=shared' .tables"),
        (
            "sqlite3-uri-local",
            "sqlite3 'file://localhost/usr/db' .tables",
        ),
        (
            "sqlite3-uri-empty-authority",
            "sqlite3 'file:///usr/db' .tables",
        ),
        ("fallocate", "fallocate -l 1M /usr/x"),
        ("mknod", "mknod /usr/x p"),
        ("ar", "ar rcs /usr/lib.a f"),
        ("ar-position", "ar rb f /usr/lib.a g"),
        ("ld", "ld -o /usr/x f.o"),
        ("strip-output", "strip -o /usr/x f"),
        ("strip", "strip /usr/x"),
        ("objcopy", "objcopy -O binary f /usr/x"),
        ("objcopy-in-place", "objcopy --strip-debug /usr/x"),
        ("objcopy-dump", "objcopy --dump-section .text=/usr/x f"),
        ("rename", "rename s/a/b/ /usr/x"),
        ("rename-util-linux", "rename x y /usr/x"),
        ("chgrp", "chgrp staff /usr/x"),
        ("setfacl", "setfacl -m u:me:r /usr/x"),
        ("xattr", "xattr -w k v /usr/x"),
        ("xattr-delete", "xattr -d k /usr/x"),
        ("codesign", "codesign -s - /usr/x"),
        ("codesign-force", "codesign -fs - /usr/x"),
        ("textutil", "textutil -convert html f -output /usr/x"),
        ("textutil-convert", "textutil -convert html /usr/x"),
        ("sips", "sips -s format png f --out /usr/x"),
        ("say", "say -o /usr/x hello"),
        ("hdiutil", "hdiutil create -size 1m /usr/x.dmg"),
        ("hdiutil-first", "hdiutil create /usr/x.dmg -srcfolder d"),
        ("install_name_tool", "install_name_tool -id x /usr/x"),
        ("screencapture", "screencapture -x /usr/x.png"),
    ];
    assert_rows(&rows, &scan, writes_usr);
    let inside = [
        ("ssh-keygen-fingerprint", "ssh-keygen -lf /usr/k"),
        ("ssh-keygen-public", "ssh-keygen -y -f /usr/k"),
        ("ssh-keygen-find", "ssh-keygen -F h -f /usr/kh"),
        ("plutil-print", "plutil -p /usr/x"),
        ("plutil-extract", "plutil -extract k raw /usr/x"),
        ("sqlite3-read-only", "sqlite3 -readonly /usr/db 'select 1'"),
        (
            "sqlite3-read-only-uri",
            "sqlite3 'file:/usr/db?mode=ro' .tables",
        ),
        ("ar-list", "ar t /usr/lib.a"),
        ("xattr-print", "xattr -p k /usr/x"),
        ("codesign-verify", "codesign -v /usr/x"),
        ("hdiutil-source", "hdiutil create -srcfolder /usr/d x.dmg"),
        ("shuf", "shuf -n 1 /usr/x"),
    ];
    assert_rows(&inside, &scan, reads_inside);
}

#[test]
fn gpg_auxiliary_outputs_are_writes_even_in_verify_mode() {
    let (_temp, project) = project();
    let scan = scanner(&project);
    let rows = [
        (
            "status",
            "gpg --batch --status-file /usr/x --verify local.sig local.txt",
        ),
        (
            "logger",
            "gpg --batch --logger-file=/usr/x --verify local.sig local.txt",
        ),
        (
            "attribute",
            "gpg --batch --attribute-file /usr/x --verify local.sig local.txt",
        ),
        (
            "primary-and-status",
            "gpg --output local.gpg --status-file /usr/x --encrypt local.txt",
        ),
    ];
    assert_rows(&rows, &scan, |asks| {
        targets(asks).any(|target| {
            target.path == Path::new("/usr/x") && target.operation == AccessOperation::Write
        })
    });
}

#[test]
fn writer_option_values_do_not_fake_read_only_modes() {
    let (_temp, project) = project();
    let scan = scanner(&project);
    let rows = [
        (
            "sqlite-separator",
            "sqlite3 -separator -readonly /usr/x .tables",
        ),
        (
            "sqlite-nullvalue",
            "sqlite3 -nullvalue --readonly /usr/x .tables",
        ),
        ("gpg-comment", "gpg --comment --verify --sign /usr/x"),
        ("gpg-recipient", "gpg -r -d --encrypt /usr/x"),
    ];
    assert_rows(&rows, &scan, writes_usr);
    assert_rows(
        &[("cpio-message", "cpio -i -M --list")],
        &scan,
        super::review_twenty_four_tests::unknown_cwd,
    );
}

#[test]
fn tar_seek_does_not_consume_the_archive_option() {
    let words = ["--seek", "-f", "/usr/x", "-c", "local.txt"];
    let writes = super::folder_options::write_folders("tar", &words);
    assert_eq!(
        writes,
        [super::folder_options::FolderWord::Raw("/usr/x".into())]
    );
    let (_temp, project) = project();
    let scan = scanner(&project);
    assert_rows(
        &[("seek", "tar --seek -f /usr/x -c local.txt")],
        &scan,
        |asks| {
            targets(asks).any(|target| {
                target.path == Path::new("/usr/x") && target.operation == AccessOperation::Write
            })
        },
    );
}

#[test]
fn rsync_remote_receivers_skip_only_receiver_outputs() {
    let (_temp, project) = project();
    let scan = scanner(&project);
    for destination in [
        "local/",
        "host:dest/",
        "user@host:dest/",
        "host::module/dest/",
        "rsync://host/module/dest/",
    ] {
        let line = format!("rsync --backup-dir /usr/backup --partial-dir /usr/partial --temp-dir /usr/temp -T /usr/short-temp --link-dest /usr/link --copy-dest /usr/copy --compare-dest /usr/compare --log-file /usr/log --write-batch /usr/batch f {destination}");
        let asks = scan(&line);
        let paths: Vec<_> = targets(&asks)
            .filter(|target| target.operation == AccessOperation::Write)
            .map(|target| target.path.clone())
            .collect();
        for path in [
            "/usr/backup",
            "/usr/partial",
            "/usr/temp",
            "/usr/short-temp",
            "/usr/link",
        ] {
            assert_eq!(
                paths.iter().any(|target| target == Path::new(path)),
                destination == "local/",
                "{line}: {asks:?}"
            );
        }
        assert!(
            paths.iter().any(|target| target == Path::new("/usr/log")),
            "{line}: {asks:?}"
        );
        assert!(
            paths.iter().any(|target| target == Path::new("/usr")),
            "{line}: {asks:?}"
        );
        assert!(
            paths
                .iter()
                .all(|target| !matches!(target.to_str(), Some("/usr/copy" | "/usr/compare"))),
            "{line}: {asks:?}"
        );
    }
    let asks = scan("rsync -T /usr/temp host:source/ local/");
    assert!(
        targets(&asks).any(|target| target.path == Path::new("/usr/temp")
            && target.operation == AccessOperation::Write),
        "{asks:?}"
    );
}

#[test]
fn rsync_reader_preserves_known_receiver_writes_when_the_receiver_is_unknown() {
    use super::folder_options::{write_folders, FolderWord};

    let paths = write_folders(
        "rsync",
        &[
            "--temp-dir",
            "/usr/temp",
            "--link-dest",
            "/usr/link",
            "f",
            r#""$PWD/dest/""#,
        ],
    );
    assert!(paths.contains(&FolderWord::Unknown), "{paths:?}");
    for path in ["/usr/temp", "/usr/link"] {
        assert!(paths.contains(&FolderWord::Raw(path.into())), "{paths:?}");
    }
}

#[test]
fn scp_reader_does_not_treat_an_expanded_destination_as_known_remote() {
    use super::folder_options::{write_folders, FolderWord};

    assert!(write_folders("scp", &["f", "host:dest/"]).is_empty());
    assert_eq!(
        write_folders("scp", &["f", "host:$dest"]),
        [FolderWord::Raw("host:$dest".into())]
    );
}

#[test]
fn rsync_expanded_destination_stays_unreadable_to_the_scanner() {
    let (_temp, project) = project();
    let scan = scanner(&project);
    for (line, literal) in [
        (
            r#"rsync --temp-dir /usr/temp f "$PWD/dest/""#,
            Some("/usr/temp"),
        ),
        (r#"rsync --link-dest /usr/link f "$receiver""#, None),
    ] {
        let asks = scan(line);
        let mut expected = serde_json::json!({
            "kind": "bash",
            "patterns": ["*"],
            "always": [],
            "unreadable": true,
            "directories": Vec::from_iter(literal),
        });
        if let Some(literal) = literal {
            expected["savable_directories"] = serde_json::json!([literal]);
        }
        assert_eq!(
            serde_json::to_value(&asks).unwrap(),
            serde_json::json!([expected]),
            "{line}: {asks:?}"
        );
        let paths: Vec<_> = asks[0]
            .targets
            .iter()
            .map(|target| target.path.as_path())
            .collect();
        assert_eq!(paths, literal.map(Path::new).as_slice(), "{line}: {asks:?}");
    }
}

#[test]
fn auxiliary_writer_options_keep_named_targets() {
    let (_temp, project) = project();
    let scan = scanner(&project);
    let outputs = [
        (
            "tar-snapshot",
            "tar -c -f local.tar --listed-incremental /usr/x f",
        ),
        ("tar-index", "tar -t -f local.tar --index-file=/usr/x"),
        ("rsync-log", "rsync --log-file /usr/x f local/"),
        ("rsync-batch", "rsync --write-batch /usr/x f local/"),
        ("pip-log", "pip --log /usr/x list"),
        ("pip-report", "pip install --dry-run --report /usr/x local"),
        (
            "pip-cache",
            "python3 -m pip --cache-dir /usr/x download local",
        ),
        ("codesign-report", "codesign -d --file-list /usr/x local"),
        (
            "codesign-entitlements",
            "codesign -d --entitlements /usr/x local",
        ),
        ("codesign-requirements", "codesign -d -r /usr/x local"),
        ("cmake-trace", "cmake --trace-redirect=/usr/x -S . -B build"),
        ("cpio-xz-flag", "cpio -J -o -O /usr/x"),
        ("darwin-linker-obsolete-flag", "ld64 -m -o /usr/x local.o"),
        (
            "codesign-cert-prefix",
            "codesign -d --extract-certificates=/usr/x local",
        ),
        (
            "gpg-current-log-spelling",
            "gpg --log-file /usr/x --verify local.sig",
        ),
        ("gcc-dependencies", "gcc -MMD -MF /usr/x -c local.c"),
        ("clang-compilation-entry", "clang -MJ/usr/x -c local.c"),
        ("link-map", "ld -Map=/usr/x -o local local.o"),
        (
            "cmake-profile",
            "cmake --profiling-format=google-trace --profiling-output=/usr/x -S . -B build",
        ),
        (
            "gpg-trust-on-import",
            "gpg --trustdb-name=/usr/x --import-ownertrust local.txt",
        ),
        ("gpg-home-on-refresh", "gpg --homedir /usr/x --refresh-keys"),
        (
            "gpg-keyring-on-delete",
            "gpg --keyring /usr/x --delete-key key",
        ),
        (
            "gpg-active-verify",
            "gpg --homedir /usr/x --auto-key-retrieve --verify local.sig",
        ),
        (
            "openssl-default-serial",
            "openssl x509 -CA /usr/ca.pem -in local -out local.crt",
        ),
    ];
    assert_rows(&outputs, &scan, writes_usr);
    let reads = [
        (
            "codesign-default-cert-prefix",
            "codesign -d --extract-certificates /usr/x",
        ),
        (
            "tar-snapshot-extract",
            "tar -x -f local.tar --listed-incremental /usr/x",
        ),
        ("pip-cache-read", "pip --cache-dir /usr/x list"),
        (
            "codesign-entitlements-input",
            "codesign -s - --entitlements /usr/x local",
        ),
        ("codesign-detached-input", "codesign -v -D /usr/x local"),
        (
            "gpg-verify-state",
            "gpg --homedir /usr/x --verify local.sig",
        ),
        (
            "gpg-decrypt-state",
            "gpg --keyring /usr/x --decrypt local.gpg",
        ),
        ("gpg-export-state", "gpg --trustdb-name /usr/x --export KEY"),
        (
            "gpg-list-state",
            "gpg --secret-keyring /usr/x --list-secret-keys",
        ),
        (
            "openssl-explicit-serial",
            "openssl x509 -CA /usr/ca.pem -set_serial 1 -in local -out local.crt",
        ),
    ];
    assert_rows(&reads, &scan, reads_inside);
}

#[test]
fn sqlite_uris_with_unmodeled_paths_require_exact_approval() {
    let (_temp, project) = project();
    let scan = scanner(&project);
    for line in [
        "sqlite3 'file:%2Fusr%2Ftest.db' .tables",
        "sqlite3 'file:db?vfs=testvfs' .tables",
        "sqlite3 'file:db?modeof=other.db' .tables",
        "sqlite3 -readonly 'file:db?vfs=testvfs' .tables",
        "sqlite3 'file://remote/db' .tables",
        "sqlite3 'file:db?mode=ro&mode=rwc' .tables",
    ] {
        let asks = scan(line);
        assert!(unreadable(&asks), "{line}: {asks:?}");
    }
}

/// The line reads `/usr/x` and writes nothing outside.
fn reads_usr_x_only(asks: &[PermissionAsk]) -> bool {
    targets(asks).any(|target| target.path == Path::new("/usr/x"))
        && targets(asks).all(|target| target.operation == AccessOperation::Read)
        && !unknown_cwd(asks)
        && !unreadable(asks)
}

/// Writing a descriptor alias reopens the file behind that descriptor
/// only, so an input redirect on another known descriptor stays a read. When the
/// line can move descriptors around (duplication, `exec`, a descriptor in
/// a variable, code it runs), every input redirect still counts.
#[test]
fn a_descriptor_alias_writes_only_the_input_on_its_own_descriptor() {
    let (_temp, project) = project();
    let scan = scanner(&project);
    let reads = [
        ("stderr", "grep k < /usr/x > /dev/stderr"),
        ("stderr-redirect", "cat < /usr/x 2> /dev/stderr"),
        ("stdout", "python3 x.py < /usr/x > /dev/stdout"),
        ("other-number", "cat 3< /usr/x > /dev/fd/4"),
    ];
    assert_rows(&reads, &scan, reads_usr_x_only);
    let writes = [
        ("same", "echo pwned < /usr/x > /dev/stdin"),
        ("same-number", "cat 3</usr/x > /dev/fd/3"),
        ("leading-zero", "cat 3</usr/x > /dev/fd/03"),
        ("duplicate", "cat < /usr/x 2>&1 > /dev/stderr"),
        ("duplicate-input", "cat 3< /usr/x 0<&3 > /dev/stdin"),
        ("exec", "exec 3<&0; cat < /usr/x > /dev/fd/3"),
        ("variable-alias", "cat < /usr/x > /dev/fd/$fd"),
        ("nested", "bash -c 'echo pwned > /dev/stderr' < /usr/x"),
    ];
    assert_rows(&writes, &scan, writes_usr);
}

#[test]
fn proc_descriptor_aliases_keep_input_write_targets() {
    let (_temp, project) = project();
    let scan = scanner(&project);
    let rows = [
        ("self", "echo x 3</usr/x >/proc/self/fd/3"),
        ("thread-self", "echo x 3</usr/x >/proc/thread-self/fd/3"),
        ("pid", "echo x 3</usr/x >/proc/123/fd/3"),
        ("dynamic-fd", "echo x 3</usr/x >/proc/self/fd/$fd"),
        ("dynamic-process", "echo x 3</usr/x >/proc/$pid/fd/4"),
        ("split-word", "echo x 3</usr/x >/proc/'self'/fd/3"),
        ("separators", "echo x 3</usr/x >/proc//self/./fd/3"),
        ("device", "echo x 3</usr/x >/dev/fd/3"),
    ];
    assert_rows(&rows, &scan, writes_usr);

    let asks = scan("echo x 3</usr/x >/proc/self/fd/4");
    let input = targets(&asks).find(|target| target.path == Path::new("/usr/x"));
    assert_eq!(
        input.map(|target| target.operation),
        Some(AccessOperation::Read)
    );
}
