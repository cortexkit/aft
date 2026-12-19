// A program that does not parse URLs opens `https://key` as `key` inside the
// folder `https:`. The saved-program scan must check that local reading, in
// every argument position a program can read a file from.

use super::{capture_list_argument_targets, AccessGrant, Path};

/// The saved-program scan of `command`: its protected-file candidates and
/// whether it left anything unknown.
fn list_scan(command: &str, root: &Path) -> (Vec<AccessGrant>, bool) {
    let (_, omitted, unknown) = capture_list_argument_targets(
        || super::super::super::scan_with_project_root(command, root, root),
        root,
        |_| false,
    );
    (omitted, unknown)
}

#[cfg(unix)]
#[test]
fn list_arguments_check_a_network_url_word_also_as_a_relative_filename() {
    let project = tempfile::tempdir().unwrap();
    let root = project.path().canonicalize().unwrap();
    std::fs::create_dir(root.join("private")).unwrap();
    std::fs::write(root.join("private/key"), "fixture").unwrap();
    // The folder named after the scheme is a link to `private` for some
    // schemes and a plain folder holding the file for others.
    for (scheme, linked) in [
        ("http", true),
        ("https", true),
        ("ftp", true),
        ("ssh", false),
        ("git", false),
        ("sftp", false),
    ] {
        let folder = root.join(format!("{scheme}:"));
        let expected = if linked {
            std::os::unix::fs::symlink("private", &folder).unwrap();
            root.join("private/key")
        } else {
            std::fs::create_dir(&folder).unwrap();
            std::fs::write(folder.join("key"), "fixture").unwrap();
            folder.join("key")
        };
        for program in ["head", "mytool"] {
            for command in [
                format!("{program} {scheme}://key"),
                format!("{program} -- {scheme}://key"),
                format!("{program} --file={scheme}://key"),
            ] {
                let (targets, unknown) = list_scan(&command, &root);
                assert!(!unknown, "{command}: {targets:?}");
                assert!(
                    targets.iter().any(|target| target.path == expected),
                    "{command}: {expected:?} missing from {targets:?}"
                );
            }
        }
    }
}

/// An unquoted pattern that matches a protected file today must not let a
/// saved program run without a card: the scan either names the match or
/// leaves the command unknown.
#[cfg(unix)]
#[test]
fn list_arguments_check_or_hold_a_pattern_matching_a_protected_file() {
    let project = tempfile::tempdir().unwrap();
    let root = project.path().canonicalize().unwrap();
    std::fs::create_dir(root.join("private")).unwrap();
    let key = root.join("private/key");
    std::fs::write(&key, "fixture").unwrap();
    for command in [
        "head private/ke?",
        "head priv*/key",
        "mytool private/ke?",
        "mytool --file=priv*/key",
    ] {
        let (targets, unknown) = list_scan(command, &root);
        assert!(
            unknown || targets.iter().any(|target| target.path == key),
            "{command}: {targets:?}"
        );
    }
}
