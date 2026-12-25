//! An agent without a project folder works in
//! `prefrontal/agents/<id>/workspace` below the CortexKit data folder. Only
//! its own session treats that folder as project code.

use super::*;
use crate::db::access_grants::ScopeRole;

const OPERATIONS: [AccessOperation; 2] = [AccessOperation::Read, AccessOperation::Write];
const PROTECTED_NAMES: [&str; 4] = ["design-tokens.css", "notes.db", "x.key", "sub/secrets.txt"];

struct Folders {
    _dir: tempfile::TempDir,
    home: PathBuf,
    data: PathBuf,
    own: PathBuf,
}

impl Folders {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let home = policy_path(dir.path()).join("home");
        let data = home.join(cortexkit_data::HOME_DATA_DIR);
        let own = data.join("prefrontal/agents/one/workspace");
        std::fs::create_dir_all(own.join("sub")).unwrap();
        Self {
            _dir: dir,
            home,
            data,
            own: policy_path(&own),
        }
    }

    fn policy(&self, root: &Path, close: bool) -> AccessPolicy {
        self.policy_with(root, |config| config.sandbox.close_cortexkit_data = close)
    }

    fn policy_with(&self, root: &Path, change: impl FnOnce(&mut Config)) -> AccessPolicy {
        let mut config = Config {
            project_root: Some(root.to_path_buf()),
            ..Config::default()
        };
        change(&mut config);
        let roots = vec![policy_path(root)];
        AccessPolicy::from_config(&config, &self.data.join("aft"), roots, &self.home)
    }
}

fn denied(policy: &AccessPolicy, operation: AccessOperation, path: &Path) -> bool {
    policy.decide_resolved(operation, &policy_path(path), false)
        == AccessDecision::Deny(AccessDenial::Floor)
}

#[test]
fn agent_workspace_opens_ordinary_names_to_its_own_session() {
    let folders = Folders::new();
    for close in [false, true] {
        let policy = folders.policy(&folders.own, close);
        for name in PROTECTED_NAMES {
            let path = folders.own.join(name);
            for operation in OPERATIONS {
                assert_eq!(
                    policy.decide_resolved(operation, &policy_path(&path), false),
                    AccessDecision::Allow,
                    "close={close} {operation:?} {name}"
                );
            }
            assert_eq!(policy.cortexkit_tree_entry_denial(&path), None, "{name}");
        }
        // The rest of the workspace is outside a project inside it: that is a
        // question for the person, no longer a protected place.
        let inner = folders.policy(&folders.own.join("sub"), close);
        assert_eq!(
            inner.decide_resolved(AccessOperation::Read, &folders.own.join("x.key"), false),
            AccessDecision::Ask,
            "close={close}"
        );
    }
}

#[test]
fn agent_workspace_stays_protected_for_every_other_session() {
    let folders = Folders::new();
    let other = folders.data.join("prefrontal/agents/two/workspace");
    let project = folders.home.join("project");
    for path in [&other, &project] {
        std::fs::create_dir_all(path).unwrap();
    }
    for root in [&other, &project, &folders.data, &folders.home] {
        let policy = folders.policy(root, false);
        assert_eq!(
            policy.own_workspace().is_some(),
            root == &other,
            "{}",
            root.display()
        );
        for name in PROTECTED_NAMES {
            let path = folders.own.join(name);
            for operation in OPERATIONS {
                assert!(
                    denied(&policy, operation, &path),
                    "{operation:?} {name} from {}",
                    root.display()
                );
            }
            assert!(policy.cortexkit_tree_entry_denial(&path).is_some());
        }
        assert!(denied(
            &folders.policy(root, true),
            AccessOperation::Read,
            &folders.own.join("plain.txt")
        ));
    }
}

#[test]
fn agent_workspace_neighbours_stay_protected() {
    let folders = Folders::new();
    let open = folders.policy(&folders.own, false);
    let closed = folders.policy(&folders.own, true);
    for relative in [
        "prefrontal/agents/one/workspace.db",
        "prefrontal/agents/one/x.key",
        "prefrontal/agents/one/workspace-old/x.key",
        "prefrontal/agents/one/WORKSPACE-2/x.key",
        "prefrontal/agents/one/deeper/workspace/x.key",
        "prefrontal/agents/x.key",
        "prefrontal/state.db",
        "alfonso/x.key",
    ] {
        let path = folders.data.join(relative);
        for operation in OPERATIONS {
            assert!(denied(&open, operation, &path), "{operation:?} {relative}");
        }
    }
    // A path that the disk has not confirmed keeps the protection in another
    // letter case, on every system.
    let spelled = folders.data.join("prefrontal/agents/one/WORKSPACE/x.key");
    assert_eq!(
        open.decide_resolved(AccessOperation::Read, &spelled, false),
        AccessDecision::Deny(AccessDenial::Floor)
    );
    for relative in [
        "prefrontal/agents/one",
        "prefrontal/agents/one/notes.txt",
        "prefrontal/agents/one/workspace-old/notes.txt",
        "prefrontal/agents/two/workspace/notes.txt",
        "prefrontal/notes.txt",
        "synapse/notes.txt",
    ] {
        for operation in OPERATIONS {
            assert!(
                denied(&closed, operation, &folders.data.join(relative)),
                "{operation:?} {relative}"
            );
        }
    }
    // Leaving the folder with `..` ends the exemption.
    for relative in ["../x.key", "sub/../../x.key", "../../two/workspace/x.key"] {
        assert!(
            denied(&open, AccessOperation::Read, &folders.own.join(relative)),
            "{relative}"
        );
    }
}

#[test]
fn agent_workspace_yields_to_storage_read_deny_and_live_databases() {
    let folders = Folders::new();
    let hidden = folders.own.join("hidden");
    let policy = folders.policy_with(&folders.own, |config| {
        config.sandbox.read_deny = vec![hidden.clone()];
        config.cache_dir = Some(folders.own.join("cache"));
    });
    let live = folders.own.join("live.db");
    std::fs::write(&live, "database").unwrap();
    assert_eq!(
        policy.decide_resolved(AccessOperation::Read, &live, false),
        AccessDecision::Allow
    );
    let key = aft_base::live_db_files::note_open(&live, "agent-workspace-test");
    // The registered file is found under another name, too.
    let alias = folders.own.join("alias.txt");
    std::fs::hard_link(&live, &alias).unwrap();
    for path in [
        &live,
        &alias,
        &hidden.join("notes.txt"),
        &folders.data.join("aft/tasks/notes.txt"),
    ] {
        for operation in OPERATIONS {
            assert!(
                denied(&policy, operation, path),
                "{operation:?} {}",
                path.display()
            );
        }
    }
    aft_base::live_db_files::note_close(&key, "agent-workspace-test");
}

#[cfg(unix)]
#[test]
fn agent_workspace_links_do_not_carry_the_exemption() {
    use std::os::unix::fs::symlink;

    let folders = Folders::new();
    let module = folders.data.join("synapse");
    let ssh = folders.home.join(".ssh");
    let other = folders.data.join("prefrontal/agents/two/workspace");
    for path in [&module, &ssh, &other] {
        std::fs::create_dir_all(path).unwrap();
    }
    let targets = [
        module.join("state.db"),
        ssh.join("id_ed25519"),
        other.join("x.key"),
    ];
    let policy = folders.policy(&folders.own, false);
    for (index, target) in targets.iter().enumerate() {
        std::fs::write(target, "private").unwrap();
        let file = folders.own.join(format!("file-{index}"));
        symlink(target, &file).unwrap();
        let folder = folders.own.join(format!("folder-{index}"));
        symlink(target.parent().unwrap(), &folder).unwrap();
        for path in [file, folder.join(target.file_name().unwrap())] {
            for operation in OPERATIONS {
                assert!(
                    denied(&policy, operation, &path),
                    "{operation:?} {}",
                    path.display()
                );
            }
        }
    }

    // A session whose own folder is a link to another agent's gets neither.
    let linked = folders.data.join("prefrontal/agents/three/workspace");
    std::fs::create_dir_all(linked.parent().unwrap()).unwrap();
    symlink(&other, &linked).unwrap();
    let policy = folders.policy(&linked, false);
    assert_eq!(policy.own_workspace(), None);
    assert!(denied(
        &policy,
        AccessOperation::Read,
        &linked.join("x.key")
    ));
}

#[test]
fn agent_workspace_changes_nothing_for_worker_checkouts() {
    let folders = Folders::new();
    let pool = folders
        .data
        .join(cortexkit_data::WORKTREES)
        .join("repo/group");
    let checkout = policy_path(&pool.join("own"));
    let sibling = policy_path(&pool.join("sibling"));
    let mut worker = folders.policy(&checkout, false);
    worker.install_scope_grants_from(
        Vec::new(),
        ScopeRole::Worker,
        &WorkerRustSources::new(|_, _| None),
    );
    assert_eq!(
        worker.outside_worker_checkout(&sibling.join("file.rs")),
        Some((checkout.as_path(), sibling.clone()))
    );
    assert_eq!(
        worker.outside_worker_checkout(&folders.own.join("file.rs")),
        None
    );
    assert!(denied(
        &worker,
        AccessOperation::Read,
        &folders.own.join("x.key")
    ));

    // A worker of the agent itself gets the agent's folder as its project. It
    // is no checkout of the pool, before and after.
    let mut own = folders.policy(&folders.own, false);
    own.install_scope_grants_from(
        Vec::new(),
        ScopeRole::Worker,
        &WorkerRustSources::new(|_, _| None),
    );
    assert_eq!(own.outside_worker_checkout(&sibling.join("file.rs")), None);
    assert_eq!(
        own.decide_resolved(AccessOperation::Read, &folders.own.join("x.key"), false),
        AccessDecision::Allow
    );
}

#[test]
fn agent_workspace_shell_grants_cover_only_the_own_folder() {
    let folders = Folders::new();
    let temp = folders.home.join("temp");
    let other = folders.data.join("prefrontal/agents/two/workspace");
    for path in [&temp, &other] {
        std::fs::create_dir_all(path).unwrap();
    }
    let policy = folders.policy(&folders.own, true);
    assert_eq!(
        policy.decide_shell_tree_write(&folders.own),
        AccessDecision::Allow
    );
    let data = &policy
        .compile_shell(temp, Vec::new(), Vec::new())
        .unwrap()
        .data_policy;
    let own = [folders.own.join("design-tokens.css")];
    let foreign = [
        policy_path(&other),
        folders.data.join("prefrontal/agents/one"),
        folders.data.join("prefrontal/agents/one/workspace.db"),
    ];
    for allow in [&data.read_allow, &data.write_allow] {
        data.validate_grants(own.iter().map(PathBuf::as_path), allow, &[])
            .unwrap();
        for path in &foreign {
            assert!(
                data.validate_grants([path.as_path()], allow, &[]).is_err(),
                "{}",
                path.display()
            );
        }
    }
}
