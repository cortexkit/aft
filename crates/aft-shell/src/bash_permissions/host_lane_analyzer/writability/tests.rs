use super::*;
use std::os::unix::fs::{symlink, PermissionsExt};

fn policy(broad: bool, trees: Vec<PathBuf>, files: Vec<PathBuf>) -> ProgramPolicy {
    ProgramPolicy::new(
        WriteBounds {
            broad,
            trees,
            files,
            ..Default::default()
        },
        Vec::new(),
    )
    .unwrap()
}

fn program(path: &Path) -> PathBuf {
    fs::copy("/bin/ls", path).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o555)).unwrap();
    path.canonicalize().unwrap()
}

fn check(policy: &ProgramPolicy, path: &Path) -> Result<(), ProgramRefusal> {
    policy.check(path, &path.canonicalize().unwrap())
}

#[test]
fn only_bound_authority_matters_except_for_hard_linked_files() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap();
    let allowed = root.join("Allowed");
    fs::create_dir(&allowed).unwrap();
    let outside = program(&root.join("outside"));
    let inside = program(&allowed.join("inside"));
    let strict = policy(false, vec![allowed.clone()], vec![]);
    assert_eq!(check(&strict, &outside), Ok(()));
    assert_eq!(check(&strict, &inside), Err(ProgramRefusal::AgentWritable));
    assert_eq!(
        check(&policy(true, vec![], vec![]), &outside),
        Err(ProgramRefusal::AgentWritable)
    );
    fs::hard_link(&outside, allowed.join("second-name")).unwrap();
    assert_eq!(check(&strict, &outside), Err(ProgramRefusal::AgentWritable));
}

#[test]
fn checks_explicit_spellings_before_merging_programs() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap();
    let writable = root.join("writable");
    fs::create_dir(&writable).unwrap();
    let program = program(&root.join("tool"));
    let alias = writable.join("alias");
    symlink("../tool", &alias).unwrap();
    let script = format!("'{}'; '{}'", program.display(), alias.display());
    let analyze = |script: &str| {
        let strict = policy(false, vec![writable.clone()], vec![]);
        super::super::analyze(
            script,
            BashShell::Bash,
            Path::new("/bin/bash"),
            &root,
            &BTreeMap::new(),
            |s, c| strict.check(s, c),
        )
    };
    assert!(analyze(&format!("'{}'", program.display())).is_ok());
    assert_eq!(
        analyze(&script),
        Err(NotProvable::ProgramPolicy(ProgramRefusal::AgentWritable))
    );
    let wrapper = root.join("env");
    fs::copy("/bin/ls", &wrapper).unwrap();
    assert_eq!(
        analyze(&format!("'{}' '{}'", wrapper.display(), alias.display())),
        Err(NotProvable::ProgramPolicy(ProgramRefusal::AgentWritable))
    );

    // The writable folder is visited even though `..` and a relative link
    // target remove it from the final path.
    let alternate = writable.join("../tool");
    assert_eq!(
        check(&policy(false, vec![writable], vec![]), &alternate),
        Err(ProgramRefusal::AgentWritable)
    );
}

#[test]
fn earlier_path_folder_is_not_part_of_the_program_chain() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap();
    let early = root.join("early");
    fs::create_dir(&early).unwrap();
    let tool = program(&root.join("ordinary-tool"));
    let strict = policy(false, vec![early.clone()], vec![]);
    let environment = BTreeMap::from([(
        "PATH".into(),
        std::env::join_paths([early, root.clone()]).unwrap(),
    )]);
    let result = super::super::analyze(
        "ordinary-tool",
        BashShell::Bash,
        Path::new("/bin/bash"),
        &root,
        &environment,
        |s, c| strict.check(s, c),
    )
    .unwrap();
    assert!(result.programs.contains(&tool));
    // The PATH-wide check (`check_search_path`) still refuses it.
    assert_eq!(
        strict.check_search_path(&environment[OsStr::new("PATH")]),
        Err(NotProvable::ProgramPolicy(ProgramRefusal::AgentWritable))
    );
}

#[test]
fn launch_shell_requires_the_canonical_name_and_passes_the_same_policy() {
    let temp = tempfile::tempdir().unwrap();
    let bash = program(&temp.path().join("bash"));
    let other = program(&temp.path().join("other"));
    let alias = temp.path().join("bash-alias");
    symlink(&other, &alias).unwrap();
    let strict = policy(false, vec![], vec![bash.clone()]);
    let analyze = |shell_path: &Path| {
        super::super::analyze(
            "/bin/ls",
            BashShell::Bash,
            shell_path,
            temp.path(),
            &BTreeMap::new(),
            |s, c| strict.check(s, c),
        )
    };
    assert_eq!(
        analyze(&bash),
        Err(NotProvable::ProgramPolicy(ProgramRefusal::AgentWritable))
    );
    assert_eq!(analyze(&alias), Err(NotProvable::LaunchShell));
    assert_eq!(
        analyze(&temp.path().join("missing")),
        Err(NotProvable::LaunchShell)
    );
}

#[cfg(target_os = "macos")]
#[test]
#[ignore = "requires a native case-insensitive test volume"]
fn case_insensitive_volume_matches_an_alternate_bound_spelling() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap();
    fs::create_dir(root.join("WritableRoot")).unwrap();
    let tool = program(&root.join("WritableRoot/tool"));
    assert_eq!(
        identity(
            &root
                .join("wRITABLErOOT")
                .metadata()
                .expect("case-insensitive volume")
        ),
        identity(&root.join("WritableRoot").metadata().unwrap())
    );
    let strict = policy(false, vec![root.join("wRITABLErOOT")], vec![]);
    assert_eq!(check(&strict, &tool), Err(ProgramRefusal::AgentWritable));
}

#[test]
fn refuses_a_path_folder_holding_a_symlink_into_the_write_bounds() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap();
    let project = root.join("project");
    let bin = root.join("bin");
    for folder in [&project, &bin] {
        fs::create_dir(folder).unwrap();
    }
    program(&bin.join("tool"));
    let elsewhere = program(&root.join("elsewhere"));
    fs::write(project.join("cli.js"), "").unwrap();
    let strict = policy(false, vec![project.clone()], vec![]);
    let search = || strict.check_search_path(bin.as_os_str());
    let refused = Err(NotProvable::ProgramPolicy(ProgramRefusal::AgentWritable));
    assert_eq!(search(), Ok(()));
    symlink(&elsewhere, bin.join("linked-elsewhere")).unwrap();
    assert_eq!(search(), Ok(()), "a link outside the bounds is fine");
    // `npm link` style: a global bin entry that points into a project, by
    // absolute and by relative target, and one whose target is not there yet.
    for target in [
        project.join("cli.js"),
        PathBuf::from("../project/cli.js"),
        project.join("not-yet-created"),
    ] {
        symlink(&target, bin.join("mytool")).unwrap();
        assert_eq!(search(), refused, "{target:?}");
        fs::remove_file(bin.join("mytool")).unwrap();
    }
    assert_eq!(search(), Ok(()));
    // A folder too large to scan is refused, without claiming it is writable.
    let large = root.join("large");
    fs::create_dir(&large).unwrap();
    for index in 0..10_001 {
        fs::write(large.join(index.to_string()), "").unwrap();
    }
    assert_eq!(
        strict.check_search_path(large.as_os_str()),
        Err(NotProvable::ProgramPolicy(
            ProgramRefusal::PolicyUnavailable
        ))
    );
}

#[test]
fn a_missing_path_folder_is_refused_when_a_write_bound_lies_at_or_below_it() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap();
    // The parent of one bound exists outside the bounds; nothing else does.
    fs::create_dir(root.join("a")).unwrap();
    symlink(root.join("cache"), root.join("link")).unwrap();
    let strict = policy(
        false,
        vec![root.join("cache"), root.join("a/b")],
        vec![root.join("files/exact")],
    );
    let search = |entry: &str| strict.check_search_path(root.join(entry).as_os_str());
    let refused = Err(NotProvable::ProgramPolicy(ProgramRefusal::AgentWritable));
    for entry in ["cache/bin", "cache", "a/b/bin", "link/bin", "files"] {
        assert_eq!(search(entry), refused, "{entry}");
    }
    for entry in ["missing/bin", "a/c/bin"] {
        assert_eq!(search(entry), Ok(()), "{entry}");
    }
}

#[test]
fn a_path_folder_link_into_a_folder_this_user_cannot_search_is_accepted() {
    use std::os::unix::fs::PermissionsExt;
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap();
    let bin = root.join("bin");
    let locked = root.join("locked");
    for folder in [&bin, &locked] {
        fs::create_dir(folder).unwrap();
    }
    // The macOS default PATH has this shape: `/usr/sbin/weakpass_edit` links
    // to `authserver/tools/weakpass` inside the root-only `authserver`.
    symlink("../locked/tools/tool", bin.join("linked")).unwrap();
    let strict = policy(false, vec![root.join("project")], vec![]);
    let below = policy(false, vec![locked.join("tools")], vec![]);
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o000)).unwrap();
    let result = strict.check_search_path(bin.as_os_str());
    // A bound below the unsearchable folder is still refused.
    let refused = below.check_search_path(bin.as_os_str());
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o755)).unwrap();
    assert_eq!(result, Ok(()));
    assert_eq!(
        refused,
        Err(NotProvable::ProgramPolicy(ProgramRefusal::AgentWritable))
    );
}
