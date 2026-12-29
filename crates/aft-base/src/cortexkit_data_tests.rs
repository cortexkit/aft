use super::*;

fn folders(base: &Path) -> (PathBuf, PathBuf) {
    let home = crate::policy_path::policy_path(base).join("home");
    let data = home.join(HOME_DATA_DIR);
    std::fs::create_dir_all(&data).unwrap();
    (home, crate::policy_path::policy_path(&data))
}

fn of(root: &Path, home: &Path) -> Option<AgentWorkspace> {
    AgentWorkspace::of_project(root, || crate::policy_path::policy_path(root), home)
}

#[test]
fn agent_workspace_is_one_exact_folder_shape() {
    let data = Path::new("/data/cortexkit");
    let own = data.join("prefrontal/agents/one/workspace");
    for inside in [own.clone(), own.join("src/lib.rs")] {
        assert_eq!(agent_workspace(data, &inside), Some(own.clone()));
    }
    for outside in [
        "prefrontal/agents/one",
        "prefrontal/agents/one/workspace.db",
        "prefrontal/agents/one/workspace-old/a",
        "prefrontal/agents/one/WORKSPACE/a",
        "Prefrontal/agents/one/workspace/a",
        "prefrontal/agents/one/two/workspace/a",
        "prefrontal/agents/workspace/a",
        "prefrontal/agents/one/workspace/../secret.key",
        "prefrontal/agents/../workspace/workspace",
        "alfonso/agents/one/workspace/a",
    ] {
        assert_eq!(
            agent_workspace(data, &data.join(outside)),
            None,
            "{outside}"
        );
    }
    assert_eq!(
        agent_workspace(data, Path::new("/x/prefrontal/agents/one/workspace")),
        None
    );
}

#[test]
fn agent_workspace_belongs_to_a_project_inside_it() {
    let dir = tempfile::tempdir().unwrap();
    let (home, data) = folders(dir.path());
    let own = data.join("prefrontal/agents/one/workspace");
    std::fs::create_dir_all(own.join("sub")).unwrap();
    for root in [own.clone(), own.join("sub")] {
        let found = of(&root, &home).expect("a project in the workspace");
        assert_eq!(found.folder(), own);
        assert!(found.holds(&own.join("design-tokens.css")));
        for outside in [
            "prefrontal/agents/two/workspace/x.key",
            "prefrontal/agents/one/workspace/../x.key",
            "prefrontal/agents/one/x.key",
        ] {
            assert!(!found.holds(&data.join(outside)), "{outside}");
        }
    }
    for root in [
        data.clone(),
        data.join("prefrontal/agents/one"),
        data.join("alfonso/worktrees/workspace"),
        home.join("workspace"),
    ] {
        std::fs::create_dir_all(&root).unwrap();
        assert_eq!(of(&root, &home), None, "{}", root.display());
    }
}

#[cfg(unix)]
#[test]
fn agent_workspace_is_not_carried_through_a_link() {
    use std::os::unix::fs::symlink;

    let dir = tempfile::tempdir().unwrap();
    let (home, data) = folders(dir.path());
    let agents = data.join("prefrontal/agents");
    let other = agents.join("two/workspace");
    std::fs::create_dir_all(&other).unwrap();
    std::fs::create_dir_all(data.join("nats/workspace")).unwrap();
    std::fs::create_dir_all(agents.join("one")).unwrap();
    symlink(&other, agents.join("one/workspace")).unwrap();
    symlink(agents.join("two"), agents.join("parent-link")).unwrap();
    std::fs::create_dir_all(agents.join("three")).unwrap();
    symlink(data.join("nats/workspace"), agents.join("three/workspace")).unwrap();
    for linked in ["one", "parent-link", "three"] {
        let root = agents.join(linked).join("workspace");
        assert_eq!(of(&root, &home), None, "{linked}");
    }
    // A link above the data folder changes no name inside it.
    let alias = dir.path().join("home-alias");
    symlink(&home, &alias).unwrap();
    let spelled = alias
        .join(HOME_DATA_DIR)
        .join("prefrontal/agents/two/workspace");
    let found = of(&spelled, &alias).expect("the same agent under another spelling");
    assert!(found.holds(&other.join("x.key")));
    assert!(found.holds(&spelled.join("x.key")));
}

#[test]
fn service_logs_can_be_read_and_nothing_else_beside_them() {
    let data = Path::new("/data/cortexkit");
    let closed = |path: &str, write| {
        matches!(
            floor(data, &data.join(path), write),
            Some(Floor::Closed("run"))
        )
    };
    for log in [
        "run/logs",
        "run/logs/subc.log",
        "run/logs/motor.stderr.log",
        "run/logs/motor.stderr.log.2",
        "run/logs/subc.2026-12-29.log",
    ] {
        assert!(
            floor(data, &data.join(log), false).is_none(),
            "{log} is open for reading"
        );
        assert!(closed(log, true), "{log} stays closed for writing");
    }
    for other in [
        "run",
        "run/subc.log",
        "run/subc-connection.json",
        "run/logs/subc.log.gz",
        "run/logs/subc.log.",
        "run/logs/connection.json",
        "run/logs/older/subc.log",
        "run/logs-old/subc.log",
    ] {
        assert!(closed(other, false), "{other} stays closed");
    }
    // The names that are closed everywhere are closed here, too.
    assert!(matches!(
        floor(data, &data.join("run/logs/token.log"), false),
        Some(Floor::Credential)
    ));
    assert!(matches!(
        floor(data, &data.join("signing/logs/a.log"), false),
        Some(Floor::Closed("signing"))
    ));
}
