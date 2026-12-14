use super::{indirect::ShellSyntax, scan::scan_with_syntax};
use crate::access_policy::{AccessGrant, AccessOperation};
use std::path::Path;

fn recovered(command: &str, project: &Path) -> Vec<AccessGrant> {
    let asks = scan_with_syntax(command, project, project, None, ShellSyntax::Bash);
    assert!(asks.iter().any(|ask| ask.unreadable), "{command}: {asks:?}");
    asks.into_iter().flat_map(|ask| ask.targets).collect()
}

#[test]
fn unreadable_paths_follow_known_launchers_and_literal_payloads() {
    let project = tempfile::tempdir().unwrap();
    let mut missed = Vec::new();
    for (command, path) in [
        ("sudo cp f /usr/aft-out", "/usr/aft-out"),
        ("sudo -u nobody tee /usr/aft-out < f", "/usr/aft-out"),
        ("env cp f /usr/aft-out", "/usr/aft-out"),
        ("env -i cp f /usr/aft-out", "/usr/aft-out"),
        ("command cp f /usr/aft-out", "/usr/aft-out"),
        ("exec cp f /usr/aft-out", "/usr/aft-out"),
        ("nice cp f /usr/aft-out", "/usr/aft-out"),
        ("nohup cp f /usr/aft-out", "/usr/aft-out"),
        ("timeout 5 cp f /usr/aft-out", "/usr/aft-out"),
        ("time cp f /usr/aft-out", "/usr/aft-out"),
        ("echo f | xargs cp -t /usr/aft-dir", "/usr/aft-dir"),
        ("xargs -a f cp -t /usr/aft-dir", "/usr/aft-dir"),
        ("watch touch /usr/aft-out", "/usr/aft-out"),
        ("bash -c 'cp f /usr/aft-out'", "/usr/aft-out"),
        ("sh -c 'touch /usr/aft-out'", "/usr/aft-out"),
        ("trap 'rm /usr/aft-out' EXIT", "/usr/aft-out"),
    ] {
        let line = format!("sed -n 'e :' f; {command}");
        let targets = recovered(&line, project.path());
        if !targets.iter().any(|target| {
            target.path == Path::new(path) && target.operation == AccessOperation::Write
        }) {
            missed.push((command, targets));
        }
    }
    assert!(missed.is_empty(), "missed literal targets: {missed:?}");
}

#[test]
fn unreadable_paths_follow_function_definition_order() {
    let project = tempfile::tempdir().unwrap();
    let before = "sed -n 'e :' f; cp f /usr/aft-out; cp() { :; }";
    let after = "sed -n 'e :' f; cp() { :; }; cp f /usr/aft-out";
    let targets = recovered(before, project.path());
    assert!(
        targets
            .iter()
            .any(|target| target.path == Path::new("/usr/aft-out")),
        "{before}: {targets:?}"
    );
    assert!(recovered(after, project.path()).is_empty());
}

#[test]
fn unreadable_paths_include_link_placements_and_pushd_folders() {
    let project = tempfile::tempdir().unwrap();
    for (command, path) in [
        ("ln -s f /usr/aft-link", "/usr/aft-link"),
        ("ln f /usr/aft-link", "/usr/aft-link"),
        ("link f /usr/aft-link", "/usr/aft-link"),
        ("pushd /usr && touch aft-out", "/usr"),
    ] {
        let targets = recovered(&format!("sed -n 'e :' f; {command}"), project.path());
        assert!(
            targets.iter().any(|target| target.path == Path::new(path)),
            "{command}: {targets:?}"
        );
    }
}

#[test]
fn unreadable_paths_include_sed_substitution_output() {
    let project = tempfile::tempdir().unwrap();
    let targets = recovered("sed -n 's/a/b/w /usr/aft-out' f", project.path());
    assert!(
        targets
            .iter()
            .any(|target| target.path == Path::new("/usr/aft-out")
                && target.operation == AccessOperation::Write),
        "{targets:?}"
    );
}

#[test]
fn unreadable_paths_keep_unicode_spaces_in_literal_operands() {
    let project = tempfile::tempdir().unwrap();
    let targets = recovered("sed -n 'e :' f; cp f /usr/aft-out\u{a0}x", project.path());
    assert!(
        targets
            .iter()
            .any(|target| target.path == Path::new("/usr/aft-out\u{a0}x")),
        "{targets:?}"
    );
}

#[test]
fn unreadable_paths_treat_an_explicit_cd_directory_as_a_read() {
    let project = tempfile::tempdir().unwrap();
    for command in ["cd /usr && ls", "cd -P /usr", "cd /usr && ls; cd -"] {
        let targets = recovered(&format!("sed -n 'e :' f; {command}"), project.path());
        let [target] = targets.as_slice() else {
            panic!("{command}: {targets:?}");
        };
        assert_eq!(target.path, Path::new("/usr"));
        assert_eq!(
            target.operation,
            AccessOperation::Read,
            "{command}: {targets:?}"
        );
    }
}

#[test]
fn unreadable_paths_do_not_place_rsync_receiver_options_on_a_potentially_remote_host() {
    let project = tempfile::tempdir().unwrap();
    for command in [
        r#"rsync --temp-dir /usr/aft-tmp f "$h:/dir""#,
        r#"rsync --link-dest /usr/aft-link f "$dest""#,
        r#"rsync --partial-dir=/usr/aft-part f "$dest""#,
        r#"rsync --backup-dir=/usr/aft-backup f "$dest""#,
        "rsync --temp-dir /usr/aft-tmp f host:/dir",
    ] {
        let targets = recovered(&format!("sed -n 'e :' f; {command}"), project.path());
        assert!(targets.is_empty(), "{command}: {targets:?}");
    }
    for receiver in [r#""$PWD/dest/""#, r#""$HOME/dest/""#, r#""/$dest/""#] {
        let command = format!("sed -n 'e :' f; rsync --temp-dir /usr/aft-tmp f {receiver}");
        let targets = recovered(&command, project.path());
        assert_eq!(targets[0].path, Path::new("/usr/aft-tmp"), "{command}");
    }
}

#[test]
fn unreadable_paths_do_not_trust_active_aliases_or_locale_strings() {
    let project = tempfile::tempdir().unwrap();
    for command in [
        "shopt -s expand_aliases\nalias touch=echo\ntouch /usr/aft-out",
        r#"cp f $"/usr/aft-out"x"#,
        r#"cp f $""/usr/aft-out"#,
    ] {
        let targets = recovered(command, project.path());
        assert!(targets.is_empty(), "{command}: {targets:?}");
    }
}
