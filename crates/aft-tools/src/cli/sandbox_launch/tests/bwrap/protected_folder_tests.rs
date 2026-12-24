//! The mounts that `sandbox.write_deny` gets from AFT's real profile.

use super::*;
use aft::sandbox_spawn::{
    resolve_sandbox_spawn, AuthenticatedPrincipal, RequestedSandboxTier, SandboxTaskKind, SpawnPlan,
};
use aft_engine::test_bridge::bash_remote::cleanup_task_temp_dir;
use aft_engine::test_bridge::bash_remote::sandbox_spawn::install_sandbox_launcher_for_test;

fn writable(snapshot: &Snapshot, path: &Path) -> bool {
    path.ancestors()
        .find_map(|path| snapshot.mounts.get(path))
        .is_none_or(|mount| matches!(mount, Mount::Guard | Mount::WriteException))
}

#[test]
fn bwrap_protected_folders_are_read_only_around_their_writable_folders() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let protected = root.join("protected");
    let project = protected.join("project");
    let storage = root.join("storage");
    for path in [
        "protected/project/inner",
        "protected/other",
        "protected/allowed/nested",
        "protected/both",
        "linked-target",
        "outside",
        "account",
        "storage",
    ] {
        fs::create_dir_all(root.join(path)).unwrap();
    }
    std::os::unix::fs::symlink(root.join("linked-target"), root.join("link")).unwrap();
    let ctx = crate::test_context(
        Box::new(aft::parser::TreeSitterProvider::new()),
        aft::config::Config {
            project_root: Some(project.clone()),
            storage_dir: Some(storage.clone()),
            ..Default::default()
        },
    );
    // The folder that holds the commands' temporary folders, once one is known.
    let mut scratch = Vec::new();
    for (number, level) in [SandboxMode::Credentials, SandboxMode::Standard]
        .into_iter()
        .enumerate()
    {
        for protect in [false, true] {
            ctx.update_config(|config| {
                config.sandbox.profile.head = level;
                config.github.shim = false;
                config.git.co_author = "off".into();
                config.sandbox.write_allow =
                    vec![protected.join("allowed"), protected.join("both")];
                config.sandbox.write_deny = if protect {
                    vec![
                        protected.clone(),
                        project.join("inner"),
                        protected.join("allowed/nested"),
                        protected.join("both"),
                        root.join("link"),
                        root.join("missing"),
                        storage.clone(),
                    ]
                    .into_iter()
                    .chain(scratch.iter().cloned())
                    .collect()
                } else {
                    vec![]
                };
            });
            let task = aft::bash_background::persistence::create_task_layout(
                &storage,
                "protected-folders",
                &format!("bash-{:016x}", number * 2 + usize::from(protect) + 1),
            )
            .unwrap();
            let executable = std::env::current_exe().unwrap();
            let _launcher = install_sandbox_launcher_for_test(&project, executable.clone());
            let plan = aft_github::worker_jail_canary::with_test_preparation_home(
                &root.join("account"),
                usize::from(level == SandboxMode::Standard),
                || {
                    resolve_sandbox_spawn(
                        &ctx,
                        &AuthenticatedPrincipal::FirstParty,
                        RequestedSandboxTier::Native,
                        SandboxTaskKind::BashForeground,
                        &task.paths.io_dir,
                        None,
                    )
                },
            );
            let SpawnPlan::Launcher { profile, .. } = plan else {
                panic!("{level}: {plan:?}")
            };
            let temp = profile.temp_dir.clone();
            scratch = vec![temp.parent().unwrap().to_path_buf()];
            let snapshot = Snapshot::take(&profile, &executable);
            cleanup_task_temp_dir(&temp).unwrap();
            let snapshot = snapshot.unwrap();
            for (path, stays_writable) in [
                (project.clone(), true),
                (project.join("inner"), false),
                (protected.join("other"), false),
                (protected.join("allowed"), true),
                (protected.join("allowed/nested"), false),
                (protected.join("both"), false),
                (root.join("linked-target"), false),
                (root.join("outside"), true),
                (task.paths.io_dir.clone(), true),
                (temp, true),
            ] {
                assert_eq!(
                    writable(&snapshot, &path),
                    stays_writable || !protect,
                    "{level} protect={protect}: {}: {:?}",
                    path.display(),
                    snapshot.mounts
                );
            }
        }
    }
}
