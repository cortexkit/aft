use super::*;
use aft_base::dir_identity::dir_identity;

fn request_with_approved_folder(
    session: &Path,
    cwd: &Path,
    approved: &Path,
) -> Result<RunRequest, exec::Error> {
    let approved_folders = [(approved.to_path_buf(), dir_identity(approved).unwrap())];
    build_remote_request(
        session,
        cwd,
        &approved_folders,
        "true",
        BTreeMap::new(),
        1800,
        &exec::PresetParams::default(),
    )
}

#[test]
fn runon_uses_approved_repository_or_its_linked_checkout() {
    let temp = tempfile::tempdir().unwrap();
    let base = temp.path().canonicalize().unwrap();
    let session = base.join("session");
    let approved = base.join("approved");
    let linked = base.join("scratch/worktree");
    let unapproved = base.join("unapproved");
    for repo in [&session, &approved, &unapproved] {
        git_fixture(repo);
    }
    add_git_worktree(&approved, &linked, "approved-side");
    // The approved folder need not be the root of its checkout.
    let folder = approved.join("packages");
    fs::create_dir(&folder).unwrap();
    let approved_folders = [(folder.clone(), dir_identity(&folder).unwrap())];

    let request = |cwd: &Path, command: &str| {
        build_remote_request(
            &session,
            cwd,
            &approved_folders,
            command,
            BTreeMap::new(),
            1800,
            &exec::PresetParams::default(),
        )
    };
    for checkout in [&approved, &linked] {
        let command = "printf changed > tracked.txt";
        let run = request(checkout, command).unwrap();
        assert!(run.siblings.is_empty());
        let refusal = runon_write_refusal(command, &run).expect("tracked edits stay refused");
        assert!(refusal.contains(checkout.join("tracked.txt").to_str().unwrap()));
        assert_remote_request_paths(run, checkout, &approved, checkout);
    }
    assert!(request(&unapproved, "true").is_err());
}

#[test]
fn runon_approved_bare_worktree_does_not_admit_sibling_repository() {
    let temp = tempfile::tempdir().unwrap();
    let base = temp.path().canonicalize().unwrap();
    let repos = base.join("repos");
    fs::create_dir(&repos).unwrap();
    let session = base.join("session");
    git_fixture(&session);
    let approved_bare = repos.join("approved.git");
    let private_bare = repos.join("private.git");
    for (name, bare) in [("approved", &approved_bare), ("private", &private_bare)] {
        let seed = base.join(format!("{name}-seed"));
        git_fixture(&seed);
        hermetic_git(
            &base,
            &[
                "clone",
                "--quiet",
                "--bare",
                seed.to_str().unwrap(),
                bare.to_str().unwrap(),
            ],
        );
    }
    let approved = base.join("approved-worktree");
    let private = base.join("private-worktree");
    add_git_worktree(&approved_bare, &approved, "approved-side");
    add_git_worktree(&private_bare, &private, "private-side");
    let approved_folders = [(approved.clone(), dir_identity(&approved).unwrap())];
    let request = |cwd: &Path| {
        build_remote_request(
            &session,
            cwd,
            &approved_folders,
            "true",
            BTreeMap::new(),
            1800,
            &exec::PresetParams::default(),
        )
    };
    request(&approved).expect("the approved bare repository's worktree is admitted");

    let refusal = request(&private)
        .expect_err("a sibling bare repository must not inherit the approval")
        .to_string();
    assert_eq!(
        refusal,
        format!(
            "remote execution protocol: cwd resolves outside the workspace key: workdir {} is in the checkout {}, which belongs to a different repository than this session's checkout {}. To build there, add that repository as a folder of this chat's project.",
            private.display(),
            private.display(),
            session.display()
        )
    );
}

#[test]
fn runon_approved_repository_admits_symlinked_workdirs() {
    let temp = tempfile::tempdir().unwrap();
    let base = temp.path().canonicalize().unwrap();
    let session = base.join("session");
    let approved = base.join("approved");
    let linked = base.join("linked");
    git_fixture(&session);
    git_fixture(&approved);
    add_git_worktree(&approved, &linked, "approved-side");

    for (name, checkout) in [("approved-alias", &approved), ("linked-alias", &linked)] {
        let alias = base.join(name);
        std::os::unix::fs::symlink(checkout, &alias).unwrap();
        let run = request_with_approved_folder(&session, &alias, &approved)
            .expect("a symlinked workdir in the approved repository is admitted");
        assert_remote_request_paths(run, checkout, &approved, &alias);
    }
}

#[test]
fn runon_approval_does_not_cross_into_nested_repositories_or_submodules() {
    let temp = tempfile::tempdir().unwrap();
    let base = temp.path().canonicalize().unwrap();
    let session = base.join("session");
    let approved = base.join("approved");
    git_fixture(&session);
    git_fixture(&approved);
    let nested = approved.join("nested");
    git_fixture(&nested);
    let submodule_source = base.join("submodule-source");
    git_fixture(&submodule_source);
    hermetic_git(
        &approved,
        &[
            "-c",
            "protocol.file.allow=always",
            "submodule",
            "add",
            "--quiet",
            submodule_source.to_str().unwrap(),
            "vendor/submodule",
        ],
    );
    let submodule = approved.join("vendor/submodule");
    assert!(submodule.join(".git").is_file());

    request_with_approved_folder(&session, &approved, &approved)
        .expect("the approved outer repository remains admitted");
    for checkout in [&nested, &submodule] {
        let refusal = request_with_approved_folder(&session, checkout, &approved)
            .expect_err("a nested repository needs its own approval")
            .to_string();
        assert!(
            refusal.contains("belongs to a different repository"),
            "{refusal}"
        );
    }
    // A submodule has its own Git identity; explicitly approving it admits that
    // checkout without treating it as part of the outer repository's identity.
    request_with_approved_folder(&session, &submodule, &submodule)
        .expect("an explicitly approved submodule is admitted");
}

#[test]
fn runon_refuses_replacement_at_approved_repository_path() {
    let temp = tempfile::tempdir().unwrap();
    let base = temp.path().canonicalize().unwrap();
    let session = base.join("session");
    let approved = base.join("approved");
    git_fixture(&session);
    git_fixture(&approved);
    let approved_folders = [(approved.clone(), dir_identity(&approved).unwrap())];

    let request = || {
        build_remote_request(
            &session,
            &approved,
            &approved_folders,
            "true",
            BTreeMap::new(),
            1800,
            &exec::PresetParams::default(),
        )
    };
    assert_remote_request_paths(request().unwrap(), &approved, &approved, &approved);

    fs::rename(&approved, base.join("original")).unwrap();
    git_fixture(&approved);

    let refusal = request().unwrap_err().to_string();
    assert!(
        refusal.contains("belongs to a different repository"),
        "{refusal}"
    );
}
