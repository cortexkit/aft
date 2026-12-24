use super::{indirect::ShellSyntax, scan::scan_with_syntax, PermissionKind};
use crate::access_policy::{AccessGrant, AccessOperation};
use std::path::Path;

fn recovered(command: &str, project: &Path) -> Vec<AccessGrant> {
    recovered_with_syntax(command, project, ShellSyntax::Bash)
}

fn recovered_with_syntax(command: &str, project: &Path, syntax: ShellSyntax) -> Vec<AccessGrant> {
    let asks = scan_with_syntax(command, project, project, None, syntax);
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
fn unreadable_paths_follow_launchers_with_redirects() {
    let project = tempfile::tempdir().unwrap();
    let exec = [
        "exec touch /usr/aft-out >log",
        "exec >log touch /usr/aft-out",
        ">log exec touch /usr/aft-out",
        "exec touch /usr/aft-out <<<log",
    ];
    let other_launchers = [
        "command >log touch /usr/aft-out",
        "env >log touch /usr/aft-out",
        "sudo >log touch /usr/aft-out",
        "nice >log touch /usr/aft-out",
        "nohup >log touch /usr/aft-out",
        "timeout >log 5 touch /usr/aft-out",
        "time touch /usr/aft-out >log",
        "xargs >log cp -t /usr/aft-out",
        "watch >log touch /usr/aft-out",
        "bash >log -c 'touch /usr/aft-out'",
        "sh >log -c 'touch /usr/aft-out'",
        "trap >log 'rm /usr/aft-out' EXIT",
    ];
    let mut missed = Vec::new();
    // The other launchers need an independent unreadable statement to enter recovery.
    for line in exec.into_iter().map(str::to_owned).chain(
        other_launchers
            .into_iter()
            .map(|command| format!("sed -n 'e :' f; {command}")),
    ) {
        let targets = recovered(&line, project.path());
        if !matches!(targets.as_slice(), [target] if target.path == Path::new("/usr/aft-out")
            && target.operation == AccessOperation::Write)
        {
            missed.push((line, targets));
        }
    }
    assert!(missed.is_empty(), "incorrect launcher targets: {missed:?}");
}

#[test]
fn unreadable_paths_do_not_infer_launcher_targets_from_unknown_argv() {
    let project = tempfile::tempdir().unwrap();
    for command in [
        "exec touch ../aft-out >log",
        r#"exec touch "$PWD/aft-out" >log"#,
        "exec() { :; }; exec touch /usr/aft-out >log",
    ] {
        assert!(recovered(command, project.path()).is_empty(), "{command}");
    }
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
fn unreadable_paths_keep_literal_link_targets_next_to_expanded_operands() {
    let project = tempfile::tempdir().unwrap();
    for (command, expected) in [
        (r#"ln -s "$source" /usr/aft-link"#, &["/usr/aft-link"][..]),
        (r#"ln "$source" /usr/aft-link"#, &["/usr/aft-link"][..]),
        (r#"link "$source" /usr/aft-link"#, &["/usr/aft-link"][..]),
        (r#"link "$source" -- /usr/aft-link"#, &["/usr/aft-link"][..]),
        (r#"ln -s "$source" -t /usr/aft-dir"#, &["/usr/aft-dir"][..]),
        (
            r#"link /usr/aft-source "$destination""#,
            &["/usr/aft-source"][..],
        ),
        (r#"ln -s "$source" /"#, &["/"][..]),
        (r#"ln -s /usr/aft-source "$destination""#, &[][..]),
    ] {
        let targets = recovered(&format!("sed -n 'e :' f; {command}"), project.path());
        let paths: Vec<_> = targets
            .iter()
            .map(|target| {
                assert_eq!(target.operation, AccessOperation::Write, "{command}");
                target.path.as_path()
            })
            .collect();
        assert_eq!(paths, expected, "{command}: {targets:?}");
    }
}

#[test]
fn unreadable_paths_keep_existing_literal_destinations() {
    let project = tempfile::tempdir().unwrap();
    for command in [
        r#"cp "$source" /usr/aft-out"#,
        r#"mv "$source" /usr/aft-out"#,
        r#"install "$source" /usr/aft-out"#,
        r#"tar -cf /usr/aft-out "$source""#,
        r#"scp "$source" /usr/aft-out"#,
        r#"rsync "$source" /usr/aft-out"#,
        r#"cmake -E create_symlink "$source" /usr/aft-out"#,
    ] {
        let targets = recovered(&format!("sed -n 'e :' f; {command}"), project.path());
        assert!(
            matches!(targets.as_slice(), [target]
                if target.path == Path::new("/usr/aft-out")
                    && target.operation == AccessOperation::Write),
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
fn unreadable_paths_keep_cd_directory_before_a_later_expansion() {
    let project = tempfile::tempdir().unwrap();
    for command in [
        r#"cd /usr "$later""#,
        r#"cd -P /usr "$later""#,
        r#"cd -- /usr "$later""#,
    ] {
        let targets = recovered(&format!("sed -n 'e :' f; {command}"), project.path());
        assert!(
            matches!(targets.as_slice(), [target]
                if target.path == Path::new("/usr")
                    && target.operation == AccessOperation::Read),
            "{command}: {targets:?}"
        );
    }
    assert!(recovered(r#"sed -n 'e :' f; cd "$first" /usr"#, project.path()).is_empty());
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
    // An assignment of another name leaves HOME as it is.
    let command = r#"X=1 env A=b bash -c 'rsync --temp-dir /usr/aft-tmp f "$HOME/dest/"'"#;
    let targets = recovered(command, project.path());
    assert_eq!(targets[0].path, Path::new("/usr/aft-tmp"), "{command}");
}

#[test]
fn unreadable_rsync_receiver_is_unknown_after_shell_directory_changes() {
    let project = tempfile::tempdir().unwrap();
    let cases = [
        r#"HOME=host:; rsync --temp-dir /usr/aft-tmp f "$HOME/dest/""#,
        r#"PWD=host:; rsync --temp-dir /usr/aft-tmp f "${PWD}/dest/""#,
        r#"export HOME=host:; rsync --temp-dir /usr/aft-tmp f "${HOME}/dest/""#,
        r#"command export 'HOME=host:'; rsync --temp-dir /usr/aft-tmp f "$HOME/dest/""#,
        r#"cd "$dir"; rsync --temp-dir /usr/aft-tmp f "$PWD/dest/""#,
        r#"builtin cd "$dir"; rsync --temp-dir /usr/aft-tmp f "$PWD/dest/""#,
        r#"export HOME=host:; bash -c 'rsync --temp-dir /usr/aft-tmp f "$HOME/dest/"'"#,
        r#"env HOME=host: bash -c 'rsync --temp-dir /usr/aft-tmp f "$HOME/dest/"'"#,
        r#"X=1 env PWD=host: sh -c 'rsync --temp-dir /usr/aft-tmp f "$PWD/dest/"'"#,
        r#"X=1 sudo HOME="$h" timeout 5 bash -c 'rsync --temp-dir /usr/aft-tmp f "$HOME/dest/"'"#,
    ];
    let unexpected: Vec<_> = cases
        .into_iter()
        .filter_map(|command| {
            let targets = recovered(command, project.path());
            (!targets.is_empty()).then_some((command, targets))
        })
        .collect();
    assert!(
        unexpected.is_empty(),
        "unknown receiver targets: {unexpected:?}"
    );
}

#[test]
fn unreadable_rsync_still_checks_local_receiver_and_other_literal_outputs_after_assignment() {
    let project = tempfile::tempdir().unwrap();
    for (command, path) in [
        (
            r#"HOME=host:; rsync --temp-dir /usr/aft-tmp f "/$dest/""#,
            "/usr/aft-tmp",
        ),
        (
            r#"HOME=host:; rsync --temp-dir /usr/aft-tmp f dest/"#,
            "/usr/aft-tmp",
        ),
        (
            r#"HOME=host:; rsync --log-file /usr/aft-log f "$HOME/dest/""#,
            "/usr/aft-log",
        ),
    ] {
        let targets = recovered(command, project.path());
        assert!(
            matches!(targets.as_slice(), [target] if target.path == Path::new(path)
            && target.operation == AccessOperation::Write),
            "{command}: {targets:?}"
        );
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

#[test]
fn unreadable_paths_do_not_trust_aliases_in_posix_mode_or_after_eval() {
    let project = tempfile::tempdir().unwrap();
    let alias = "alias touch=echo\ntouch /usr/aft-out";
    let cases = [
        (format!("set -o posix\n{alias}"), ShellSyntax::Bash),
        (format!("POSIXLY_CORRECT=1\n{alias}"), ShellSyntax::Bash),
        (
            format!("eval 'shopt -s expand_aliases'\n{alias}"),
            ShellSyntax::Bash,
        ),
        (format!("sh -c '{alias}'"), ShellSyntax::Bash),
        (alias.to_owned(), ShellSyntax::Posix),
    ];
    let unexpected: Vec<_> = cases
        .iter()
        .filter_map(|(command, syntax)| {
            let targets = recovered_with_syntax(command, project.path(), *syntax);
            (!targets.is_empty()).then_some((command, targets))
        })
        .collect();
    assert!(unexpected.is_empty(), "aliased targets: {unexpected:?}");
}

#[test]
fn unreadable_paths_keep_targets_in_statements_without_locale_quotes() {
    let project = tempfile::tempdir().unwrap();
    for command in [
        r#"cp f /usr/aft-out; echo $"hi""#,
        r#"echo $"hi"; cp f /usr/aft-out"#,
        r#"echo >$"/usr/aft-translated"; echo >/usr/aft-out"#,
    ] {
        let targets = recovered(command, project.path());
        assert_eq!(targets.len(), 1, "{command}: {targets:?}");
        assert_eq!(targets[0].path, Path::new("/usr/aft-out"), "{command}");
    }
}

#[test]
fn unreadable_paths_keep_targets_after_shopt_queries_and_disables() {
    let project = tempfile::tempdir().unwrap();
    for flag in ["-u", "-q"] {
        let command = format!("shopt {flag} expand_aliases; cp f /usr/aft-out");
        let targets = recovered(&command, project.path());
        assert_eq!(targets.len(), 1, "{command}: {targets:?}");
        assert_eq!(targets[0].path, Path::new("/usr/aft-out"), "{command}");
    }
}

#[test]
fn unreadable_paths_keep_sed_output_names_through_the_newline() {
    let project = tempfile::tempdir().unwrap();
    let unexpected: Vec<_> = [
        ("s/a/b/w /usr/aft-out;p", "/usr/aft-out;p"),
        ("s/a/b/w /usr/aft-out}\np", "/usr/aft-out}"),
        ("w /usr/aft-out;p", "/usr/aft-out;p"),
        ("s/a/b/ew /usr/aft-out", "/usr/aft-out"),
    ]
    .into_iter()
    .filter_map(|(script, path)| {
        let targets = recovered(&format!("sed -n '{script}' f"), project.path());
        (!matches!(targets.as_slice(), [target] if target.path == Path::new(path)
            && target.operation == AccessOperation::Write))
        .then_some((script, targets))
    })
    .collect();
    assert!(
        unexpected.is_empty(),
        "incorrect sed targets: {unexpected:?}"
    );
}

#[test]
fn readable_pushd_follows_the_end_of_options() {
    let project = tempfile::tempdir().unwrap();
    for command in ["pushd -- /usr", "pushd '--' /usr"] {
        let asks = scan_with_syntax(
            command,
            project.path(),
            project.path(),
            None,
            ShellSyntax::Bash,
        );
        let [ask] = asks.as_slice() else {
            panic!("expected one outside-directory ask: {command}: {asks:?}");
        };
        assert_eq!(ask.kind, PermissionKind::ExternalDirectory);
        assert!(!ask.unreadable);
        assert!(matches!(ask.targets.as_slice(), [target]
            if target.path == Path::new("/usr") && target.operation == AccessOperation::Read));
    }
}

/// The folders that the unreadable ask of `command` gives to the host.
#[cfg(unix)]
fn directories(command: &str, project: &Path, cwd: &Path) -> Vec<String> {
    let known = known_directories(command, project, cwd).expect("the scanner read this line");
    assert_eq!(known.savable_directories, known.directories, "{command}");
    known.directories
}

#[cfg(unix)]
fn known_directories(command: &str, project: &Path, cwd: &Path) -> Option<super::Directories> {
    let asks = scan_with_syntax(command, project, cwd, None, ShellSyntax::Bash);
    let ask = asks.iter().find(|ask| ask.unreadable);
    ask.unwrap_or_else(|| panic!("{command}: {asks:?}"))
        .directories
        .clone()
}

#[cfg(target_os = "linux")]
#[test]
fn a_process_folder_is_known_but_not_savable() {
    let project = tempfile::tempdir().unwrap();
    let process = std::path::PathBuf::from(format!("/proc/{}", std::process::id()));
    let known = known_directories("X=1 cat status /usr/aft-other", project.path(), &process);
    let folder = format!("{}/*", process.display());
    assert_eq!(
        known,
        Some(super::Directories {
            directories: vec![folder, "/usr/aft-other".into()],
            savable_directories: vec!["/usr/aft-other".into()],
        })
    );
}

#[cfg(unix)]
#[test]
fn unreadable_ask_names_the_outside_folders_it_knows() {
    let project = tempfile::tempdir().unwrap();
    let file = Path::new("/etc/hosts").canonicalize().unwrap();
    let file = file.to_str().unwrap();
    for (command, expected) in [
        ("X=1 rm -rf /srv/aft-other", &["/srv/aft-other"][..]),
        ("X=1 cat /srv/aft-other", &["/srv/aft-other"][..]),
        (
            "X=1 timeout 5 rm -rf /srv/aft-other",
            &["/srv/aft-other"][..],
        ),
        ("X=1 env A=b rm -rf /srv/aft-other", &["/srv/aft-other"][..]),
        (
            "X=1 sudo A=b rm -rf /srv/aft-other",
            &["/srv/aft-other"][..],
        ),
        (
            "$X; env GIT_PAGER=x timeout 5 rm -rf /srv/aft-other",
            &["/srv/aft-other"][..],
        ),
        ("cat /etc/hosts; $X", &[file][..]),
        (
            "X=1 rm /srv/aft-a /srv/aft-b /srv/aft-a",
            &["/srv/aft-a", "/srv/aft-b"][..],
        ),
        // The path of a variable, a project path and a path of the system's
        // temporary folder are not known outside folders.
        ("X=1 rm -rf \"$D/other\"", &[][..]),
        ("X=1 rm -rf build", &[][..]),
        ("X=1 rm -rf /tmp/aft-other", &[][..]),
    ] {
        let found = directories(command, project.path(), project.path());
        assert_eq!(found, expected, "{command}");
    }
}

#[cfg(unix)]
#[test]
fn a_line_that_was_not_read_gives_no_folders_if_it_can_name_one() {
    let project = tempfile::tempdir().unwrap();
    let inside = format!("cat '{}/a'; echo 'unclosed", project.path().display());
    for (command, listed) in [
        ("cat /usr/aft-other; echo 'unclosed", false),
        ("cat ~aft-no-user/a; echo 'unclosed", false),
        ("cat \"/usr/aft-other\"; echo 'unclosed", false),
        ("cat /tmp/../usr/aft-other; echo 'unclosed", false),
        ("cat $'\\x2fusr/aft-other'; echo 'unclosed", false),
        ("a=/usr/aft-other; cat $a; echo 'unclosed", false),
        ("POSIXLY_CORRECT=1; cat /usr/aft-other; $X", false),
        ("X=1 bash -c \"cat /usr/aft-other; echo 'unclosed\"", false),
        // These lines have no outside path that could be lost.
        ("echo 'unclosed", true),
        ("cat a/usr/b >/dev/null; echo 'unclosed", true),
        ("cat /tmp/aft-other; echo 'unclosed", true),
        (inside.as_str(), true),
    ] {
        let known = known_directories(command, project.path(), project.path());
        let expected = listed.then(super::Directories::default);
        assert_eq!(known, expected, "{command}");
    }
}

/// An empty list says that the line has no outside folder, so the host asks
/// nothing.
#[cfg(unix)]
#[test]
fn a_line_with_an_outside_path_never_gives_an_empty_list() {
    let project = tempfile::tempdir().unwrap();
    for (command, empty) in [
        ("X=1 rm -rf /srv/other/*", false),
        ("rm -rf /srv/{a,b}; X=1 true", false),
        ("rm -rf /srv/other/$name; X=1 true", false),
        ("X=1 rm -rf \"/srv/other/\"$name", false),
        ("X=1 rm -rf \"$HOME/$name\"", false),
        ("X=1 echo a >/srv/other/$name", false),
        ("X=1 cd /srv/$name", false),
        ("X=1 ln -s a /srv/$name", false),
        ("X=1 ln -s -t /srv/$name a", false),
        ("X=1 ln /srv/$name b", false),
        ("X=1 tee /srv/$name", false),
        ("X=1 bash -c 'rm /srv/other/$name'", false),
        ("X=1 git -C /srv/$name commit -m a", false),
        ("X=1 strace rm -rf /srv/other", false),
        ("X=1 strace -f -o log rm -rf /srv/other", false),
        ("strace rm -rf /srv/other; $X", false),
        ("$x rm -rf /srv/other", false),
        ("f() { \"$@\"; }; X=1 f rm -rf /srv/other", false),
        ("find a -exec cp {} /srv/other \\;", false),
        ("X=1 flock a rm -rf /srv/{a,b}", false),
        ("$SUDO sed -i s/a/b/ /srv/other", false),
        ("X=1 strace find /srv/other -delete", false),
        ("X=1 ln /srv/other b", false),
        // These lines have no outside path, or a readable line does not ask for it.
        ("X=1 rm -rf *", true),
        // The source of a symbolic link is only text.
        ("X=1 ln -sf \"$HOME/aft-other\" ./b", true),
        ("X=1 ln -s ~/aft-other b", true),
        ("X=1 ln -s /srv/$name b", true),
        ("X=1 rm -rf /tmp/aft-other/$name", true),
        ("X=1 rm -rf \"$D/other\"", true),
        ("X=1 rm -rf \"${D}/other\"", true),
        ("X=1 rm -rf \"${D%/*}/other\"", true),
        ("X=1 rm -rf \"${D:-/tmp}/other\"", true),
        ("X=1 rm -rf \"${D:-/srv}/other\"", false),
        (
            "X=1 echo a >\"$(git -C a rev-parse --git-dir)/owner\"",
            true,
        ),
        ("X=1 echo a >`pwd`/owner", true),
        ("X=1 cat <(ls a/b)", true),
        ("X=1 rm -rf \"$D\":/srv/other", false),
        ("X=1 ls /srv/other/*", true),
        ("X=1 git commit -m \"see /srv/other $x\"", true),
        ("X=1 strace rm -rf build", true),
        ("X=1 strace ls /srv/other", true),
        ("$SUDO sed -n 1p /srv/other", true),
        ("find a -name \"$name\" -exec cp {} b \\;", true),
    ] {
        let known = known_directories(command, project.path(), project.path());
        let found = known.is_some_and(|known| known.directories.is_empty());
        assert_eq!(found, empty, "{command}");
    }
}

/// The shell expands these words, but to a place that the scanner knows.
#[cfg(unix)]
#[test]
fn unreadable_ask_names_the_folders_of_the_home_folder() {
    let project = tempfile::tempdir().unwrap();
    let home = std::env::var("HOME").unwrap();
    let literal = format!("X=1 rm -rf '{home}/aft-other'");
    let expected = directories(&literal, project.path(), project.path());
    for command in [
        "X=1 rm -rf ~/aft-other",
        "X=1 rm -rf \"$HOME/aft-other\"",
        "X=1 rm -rf \"${HOME}/aft-other\"",
        "X=1 echo a >~/aft-other",
        "X=1 cd ~/aft-other",
        "X=1 ln -sf ~/aft-source ~/aft-other",
        "X=1 ln -s -t ~/aft-other a",
        "X=1 ln ~/aft-other b",
        "X=1 bash -c 'rm -rf ~/aft-other'",
        "cd ~/aft-other; X=1 true",
        "cd sub; rm ~/aft-other; X=1 true",
        "cd sub; X=1 bash -c 'rm -rf ~/aft-other'",
        "export A=b; X=1 rm -rf ~/aft-other",
    ] {
        let found = directories(command, project.path(), project.path());
        assert_eq!(found, expected, "{command}");
        // The refusal of outside paths does not change.
        assert!(recovered(command, project.path()).is_empty(), "{command}");
    }
    // The line can change the home folder.
    let command = "HOME=$x; rm -rf \"$HOME/aft-other\"";
    assert_eq!(
        known_directories(command, project.path(), project.path()),
        None
    );
}

#[cfg(unix)]
#[test]
fn unreadable_ask_names_an_outside_working_folder_once() {
    let project = tempfile::tempdir().unwrap();
    let outside = Path::new("/usr").canonicalize().unwrap();
    let folder = format!("{}/*", outside.display());
    assert_eq!(
        directories("X=1 rm -rf aft-other", project.path(), &outside),
        [folder.as_str()]
    );
    for command in ["touch a; X=1 rm b", "touch a; $X", "cp -r a b; X=1 rm c"] {
        let asks = scan_with_syntax(command, project.path(), &outside, None, ShellSyntax::Bash);
        let named = asks
            .iter()
            .flat_map(|ask| match ask.kind {
                PermissionKind::ExternalDirectory => ask.patterns.as_slice(),
                PermissionKind::Bash => ask
                    .directories
                    .as_ref()
                    .map_or(&[][..], |known| known.directories.as_slice()),
            })
            .filter(|pattern| **pattern == folder)
            .count();
        assert_eq!(named, 1, "{command}: {asks:?}");
    }
}

#[cfg(unix)]
#[test]
fn a_readable_ask_has_no_directories_field() {
    let project = tempfile::tempdir().unwrap();
    let asks = scan_with_syntax(
        "rm -rf /srv/aft-other",
        project.path(),
        project.path(),
        None,
        ShellSyntax::Bash,
    );
    assert!(asks.iter().any(|ask| ask.patterns == ["/srv/aft-other"]));
    for ask in &asks {
        let json = serde_json::to_value(ask).unwrap();
        assert!(json.get("directories").is_none(), "{json}");
    }
}

/// A relative path has a known place up to the first folder change.
#[cfg(unix)]
#[test]
fn unreadable_ask_names_a_relative_path_that_leaves_the_project() {
    let folder = tempfile::tempdir_in(std::env::var("HOME").unwrap()).unwrap();
    let folder = folder.path().canonicalize().unwrap();
    let project = folder.join("project");
    std::fs::create_dir_all(project.join("sub")).unwrap();
    // As for a readable line, the list has the folder of the path.
    let other = format!("{}/*", folder.display());
    for (command, named) in [
        ("X=1 rm -rf ../other", true),
        ("X=1 rm -rf \"$PWD/../other\"", true),
        ("X=1 rm -rf \"${PWD}/../other\"", true),
        ("X=1 echo a >../other", true),
        ("X=1 cd ../other", true),
        ("X=1 tar -C ../other -xf a.tar", true),
        ("X=1 bash -c 'rm ../other'", true),
        ("rm ../other; cd sub; $X", true),
        // These paths stay in the project, or their place is not known.
        ("X=1 rm -rf sub/../a *", false),
        ("cd sub; X=1 rm -rf ../a", false),
        ("cd \"$D\"; X=1 rm -rf ../other", false),
        ("PWD=/srv; X=1 rm -rf \"$PWD/../other\"", false),
        ("X=1 env -C sub rm ../a", false),
    ] {
        let expected: &[&str] = if named { &[other.as_str()] } else { &[] };
        let found = directories(command, &project, &project);
        assert_eq!(found, expected, "{command}");
        // The refusal of outside paths does not change.
        assert!(recovered(command, &project).is_empty(), "{command}");
    }
    // From an outside folder, the list has the path and this folder.
    let start = folder.join("start");
    std::fs::create_dir(&start).unwrap();
    assert_eq!(
        directories("X=1 rm a ../other", &project, &start),
        [other, format!("{}/*", start.display())]
    );
    // A folder below the start has its own name too: a rule can deny only that one.
    std::fs::create_dir(start.join("private")).unwrap();
    for path in [
        "private",
        "private/file",
        "./private/file",
        "\"$PWD/private/file\"",
    ] {
        let command = format!("X=1 rm -rf {path}");
        let found = directories(&command, &project, &start);
        let private = format!("{}/private/*", start.display());
        assert!(found.contains(&private), "{command}: {found:?}");
        assert!(
            found.contains(&format!("{}/*", start.display())),
            "{command}: {found:?}"
        );
    }
}
