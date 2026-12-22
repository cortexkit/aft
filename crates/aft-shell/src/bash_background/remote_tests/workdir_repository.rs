use super::*;
use aft_base::dir_identity::dir_identity;

#[tokio::test]
async fn runon_workdir_refresh_does_not_block_background_admission() {
    use crate::bash_background::{BashShell, HardKill, TaskSlot, WorkdirFolderRefresh};
    use tokio::sync::oneshot;

    let temp = tempfile::tempdir().unwrap();
    let base = temp.path().canonicalize().unwrap();
    let root = base.join("session");
    let unapproved = base.join("unapproved");
    git_fixture(&root);
    git_fixture(&unapproved);
    let registry = registry();
    let daemon =
        crate::exec_remote::wire_fixture::daemon_with_clients(Script::Plain, "exec-remote/v1", 2)
            .await;
    let mut launch = launch(daemon.connection.clone());
    launch.explicit_runon = true;
    let start_remote = {
        let registry = registry.clone();
        let root = root.clone();
        move |launch| {
            registry.spawn_remote(
                launch,
                SpawnPlan::Unsandboxed,
                "printf remote",
                resolve_posix_shell(),
                "session".into(),
                unapproved.clone(),
                HashMap::new(),
                HardKill::After(Duration::from_secs(30)),
                None,
                root.clone(),
                TaskSlot::Background { max: 2 },
                false,
                false,
                Some(root.clone()),
            )
        }
    };
    let without_refresh = terminal(&registry, &start_remote(launch.clone()).unwrap()).await;

    let (entered, waiting) = oneshot::channel();
    let (end_budget, budget_ended) = oneshot::channel();
    let stalled_registry = std::sync::Mutex::new(Some((entered, budget_ended)));
    launch.refresh_workdir_folders = Some(WorkdirFolderRefresh(Arc::new(move || {
        let (entered, budget_ended) = stalled_registry.lock().unwrap().take().unwrap();
        entered.send(()).unwrap();
        // The registry never supplies approvals. End the simulated budget on an
        // event so it cannot expire before the competing launch gets a turn.
        let _ = budget_ended.blocking_recv();
        Vec::new()
    })));
    let mut remote = tokio::task::spawn_blocking(move || start_remote(launch));
    let watchdog = Duration::from_secs(15);
    tokio::time::timeout(watchdog, waiting)
        .await
        .unwrap()
        .unwrap();
    let full = registry
        .check_background_slot(TaskSlot::Background { max: 1 }, "local-session")
        .expect_err("the pending remote task must already hold its slot");
    assert!(full.contains("1 held by other sessions"), "{full}");
    let mut local = tokio::task::spawn_blocking({
        let registry = registry.clone();
        move || {
            registry.spawn_with_shell(
                SpawnPlan::Unsandboxed,
                "printf local",
                BashShell::Bash,
                resolve_posix_shell(),
                "local-session".into(),
                root.clone(),
                HashMap::new(),
                HardKill::After(Duration::from_secs(30)),
                None,
                root.clone(),
                2,
                false,
                false,
                Some(root),
            )
        }
    });
    let started = tokio::time::timeout(watchdog, async {
        let local = (&mut local).await.unwrap();
        let remote = (&mut remote).await.unwrap();
        (local, remote)
    })
    .await;
    let _ = end_budget.send(());
    let (local, remote) =
        started.expect("both launches must return before the refresh budget ends");
    let local = local.unwrap();
    let with_refresh = terminal(&registry, &remote.unwrap()).await;
    assert_eq!(with_refresh.info.status, without_refresh.info.status);
    assert_eq!(with_refresh.exit_code, without_refresh.exit_code);
    assert_eq!(with_refresh.output_preview, without_refresh.output_preview);
    assert_eq!(
        serde_json::to_value(with_refresh.remote_refusal).unwrap(),
        serde_json::to_value(without_refresh.remote_refusal).unwrap(),
    );
    assert!(with_refresh
        .output_preview
        .contains("belongs to a different repository"));
    assert!(exec_runs(&daemon).is_empty());
    let local = wait_for("local background task must finish", || {
        registry
            .observed_status(&local, "local-session", 4096)
            .filter(|snapshot| snapshot.info.status.is_terminal())
    })
    .await;
    assert_eq!(local.info.status, BgTaskStatus::Completed);
}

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
