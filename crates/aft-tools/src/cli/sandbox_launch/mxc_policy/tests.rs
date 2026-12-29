use super::*;

fn path(relative: &str) -> PathBuf {
    let root = if cfg!(windows) {
        "C:/fixture"
    } else {
        "/fixture"
    };
    Path::new(root).join(relative)
}

fn profile(mode: SandboxMode) -> SandboxProfile {
    serde_json::from_value(json!({
        "v": aft_db::sandbox_profile::SANDBOX_PROFILE_VERSION,
        "mode": mode,
        "temp_dir": path("temp"),
        "writable_roots": [path("work")],
        "write_deny_nested": [],
        "read_deny": [],
        "socket_deny": [],
        "cache_roots": [],
    }))
    .unwrap()
}

fn paths(policy: &Value, list: &str) -> BTreeSet<PathBuf> {
    serde_json::from_value(policy["filesystem"][list].clone()).unwrap()
}

#[test]
fn mxc_policy_active_levels_allow_public_egress_and_host_loopback() {
    assert!(compile(&profile(SandboxMode::Off), Egress::Allow)
        .unwrap()
        .is_none());
    for mode in [
        SandboxMode::Credentials,
        SandboxMode::Standard,
        SandboxMode::Strict,
    ] {
        let compiled = compile(&profile(mode), Egress::Allow).unwrap().unwrap();
        assert_eq!(compiled["version"], "1.0.0");
        assert_eq!(compiled["containment"], "processcontainer");
        assert_eq!(compiled["ui"]["disable"], false);
        assert_eq!(compiled["network"]["egress"]["default"], "allow");
        assert_eq!(
            compiled["network"]["ingress"],
            json!({"default":"deny", "hostLoopback":"allow"})
        );
        assert_eq!(
            paths(&compiled, "readwritePaths"),
            BTreeSet::from([path("work"), path("temp")])
        );
    }
}

#[test]
fn mxc_call_capability_changes_only_a_local_secret_request() {
    let compiled = compile(&profile(SandboxMode::Strict), Egress::Allow)
        .unwrap()
        .unwrap();
    let mut request = compiled.clone();
    grant_call_capability(&mut request, None);
    assert_eq!(request.to_string(), compiled.to_string());
    grant_call_capability(&mut request, Some("aftSecretTest"));
    let added = request.as_object_mut().unwrap().remove("processContainer");
    assert_eq!(added, Some(json!({"capabilities": ["aftSecretTest"]})));
    assert_eq!(request, compiled);
}

#[test]
fn mxc_policy_deny_egress_retains_loopback_and_encodes_port_rules() {
    let mut profile = profile(SandboxMode::Strict);
    profile.loopback_tcp_connect_deny = vec![4226, 4226, 4227];
    let compiled = compile(&profile, Egress::Deny).unwrap().unwrap();
    assert_eq!(compiled["network"]["ingress"]["hostLoopback"], "allow");
    assert_eq!(
        compiled["network"]["egress"],
        json!({
            "default": "deny",
            "deny": [{
                "to": [{"cidr": "127.0.0.0/8"}, {"cidr": "::1/128"}],
                "ports": [{"protocol":"tcp", "port":4226}, {"protocol":"tcp", "port":4227}],
            }],
        })
    );
}

#[test]
fn mxc_policy_keeps_private_carveouts_without_overriding_the_credential_floor() {
    let mut profile = profile(SandboxMode::Standard);
    profile
        .writable_roots
        .extend([path("private/worktree"), path("work/HIDDEN/child")]);
    profile.writable_files.push(path("private/ungranted"));
    profile.write_deny.push(path("work/.git/config"));
    profile.read_allow.push(path("work/hidden/child"));
    profile.read_deny.push(path("work/hidden"));
    profile.data_policy.deny.push(path("private"));
    profile
        .data_policy
        .write_allow
        .push(path("private/worktree"));
    profile
        .data_policy
        .read_allow
        .extend([path("private"), path("private/tools")]);
    let compiled = compile(&profile, Egress::Allow).unwrap().unwrap();
    assert_eq!(
        paths(&compiled, "readwritePaths"),
        BTreeSet::from([path("work"), path("temp"), path("private/worktree")])
    );
    assert_eq!(
        paths(&compiled, "readonlyPaths"),
        BTreeSet::from([path("work/.git/config"), path("private/tools")])
    );
    assert_eq!(
        paths(&compiled, "deniedPaths"),
        BTreeSet::from([path("work/hidden"), path("private")])
    );
}

#[test]
fn mxc_policy_mandatory_controls_stay_readonly_in_private_checkout_for_both_roles() {
    let checkout = path("private/worktree");
    let mandatory = [
        checkout.join(".git/config"),
        checkout.join(".git/hooks"),
        checkout.join(".cortexkit/aft.jsonc"),
    ];
    let worker_control = checkout.join(".mcp.json");
    let credential = checkout.join("credential");
    let ungranted = path("private/other");
    for (mode, worker) in [
        (SandboxMode::Credentials, false),
        (SandboxMode::Credentials, true),
        (SandboxMode::Standard, false),
        (SandboxMode::Standard, true),
        (SandboxMode::Strict, false),
        (SandboxMode::Strict, true),
    ] {
        let mut profile = profile(mode);
        let mut expected = BTreeSet::from(mandatory.clone());
        profile.writable_roots.push(checkout.clone());
        profile.write_deny.extend(mandatory.clone());
        if worker && mode != SandboxMode::Credentials {
            profile.write_deny.push(worker_control.clone());
            expected.insert(worker_control.clone());
        }
        profile
            .write_deny
            .extend([credential.clone(), ungranted.clone()]);
        profile.read_deny.push(credential.clone());
        profile.data_policy.deny.push(path("private"));
        profile.data_policy.write_allow.push(checkout.clone());
        profile.data_policy.read_allow.push(checkout.clone());
        profile.worker_jail = worker;

        let compiled = compile(&profile, Egress::Allow).unwrap().unwrap();
        assert!(paths(&compiled, "readwritePaths").contains(&checkout));
        assert_eq!(
            paths(&compiled, "readonlyPaths"),
            expected,
            "mode={mode}, worker={worker}"
        );
        assert_eq!(
            paths(&compiled, "deniedPaths"),
            BTreeSet::from([path("private"), credential.clone()])
        );

        profile.data_policy.read_allow.clear();
        let compiled = compile(&profile, Egress::Allow).unwrap().unwrap();
        assert!(paths(&compiled, "readonlyPaths").is_empty());
    }
}

#[test]
fn mxc_policy_worker_checkout_is_granted_in_fixture_and_alfonso_layouts() {
    use aft_base::config::Config;
    use aft_base::cortexkit_data::{HOME_DATA_DIR, WORKTREES};
    use aft_db::access_policy::AccessPolicy;

    let root = tempfile::tempdir().unwrap();
    let root = root.path().canonicalize().unwrap();
    let home = root.join("home");
    let storage = root.join("storage");
    let temp = storage.join("mxc-temp");
    let data = home.join(HOME_DATA_DIR);
    std::fs::create_dir_all(&temp).unwrap();

    for (private_store, checkout) in [
        (storage.clone(), storage.join("checkout")),
        (data.clone(), data.join(WORKTREES).join("checkout")),
        (
            data.clone(),
            data.join("prefrontal").join("agents/agent-1/workspace"),
        ),
    ] {
        std::fs::create_dir_all(&checkout).unwrap();
        let checkout = checkout.canonicalize().unwrap();
        let controls = [checkout.join(".mcp.json"), checkout.join(".envrc")];
        std::fs::write(&controls[0], "{}").unwrap();
        let config = Config {
            project_root: Some(checkout.clone()),
            storage_dir: Some(storage.clone()),
            ..Config::default()
        };
        let mut access =
            AccessPolicy::from_config(&config, &storage, vec![checkout.clone()], &home);
        // The Windows resolver explicitly grants the resolved checkout, even
        // when the session or the agent's data store contains it.
        access.private_stores.deny.push(storage.clone());
        access.private_stores.read_allow.push(checkout.clone());
        access.private_stores.write_allow.push(checkout.clone());
        let mut profile = access
            .compile_shell(temp.clone(), Vec::new(), Vec::new())
            .unwrap();
        profile.worker_jail = true;
        profile.write_deny.extend(controls.clone());

        for mode in [SandboxMode::Standard, SandboxMode::Strict] {
            profile.mode = mode;
            let canonical = profile.clone().canonicalize_for_launch().unwrap();
            let compiled = compile(&canonical, Egress::Allow).unwrap().unwrap();
            let filesystem = &compiled["filesystem"];
            assert!(
                paths(&compiled, "readwritePaths").contains(&checkout),
                "{mode}: {filesystem}"
            );
            for control in &controls {
                assert!(
                    paths(&compiled, "readonlyPaths").contains(control),
                    "{mode}: {filesystem}"
                );
            }
            let denied = paths(&compiled, "deniedPaths");
            assert!(denied.contains(&private_store), "{mode}: {filesystem}");
            assert!(
                denied.iter().all(|deny| !under(deny, &checkout)),
                "{mode}: {filesystem}"
            );
        }
    }
}

#[test]
fn mxc_policy_cargo_cache_files_are_writable_without_granting_credentials_or_home() {
    let mut profile = profile(SandboxMode::Credentials);
    let home = path("work/.cargo");
    let registry = home.join("registry");
    let git = home.join("git");
    let alias = path("work/git-secret");
    profile.deny_prefixes.push(home.join("credentials"));
    profile.read_deny.push(alias.clone());
    profile.writable_roots.extend([
        home.clone(),
        registry.clone(),
        git.clone(),
        home.join("other"),
    ]);
    let cache_files = [
        ".package-cache",
        ".package-cache-mutate",
        ".global-cache",
        ".global-cache-journal",
        ".global-cache-wal",
        ".global-cache-shm",
    ]
    .map(|name| home.join(name));
    profile.writable_files.extend(cache_files.clone());
    profile.writable_files.extend([
        home.join("credentials.toml"),
        home.join(".global-cache-extra"),
        home.join(".global-cache/child"),
    ]);
    let expected = BTreeSet::from([path("work"), path("temp"), registry, git]);
    let compiled = compile(&profile, Egress::Allow).unwrap().unwrap();
    assert_eq!(
        paths(&compiled, "readwritePaths"),
        expected.iter().cloned().chain(cache_files).collect()
    );
    assert_eq!(
        paths(&compiled, "readonlyPaths"),
        BTreeSet::from([home.clone()])
    );
    assert_eq!(
        paths(&compiled, "deniedPaths"),
        BTreeSet::from([
            home.join("credentials"),
            home.join("credentials.toml"),
            alias,
        ])
    );

    profile.writable_files.clear();
    profile.writable_roots.push(home.join(".global-cache"));
    let compiled = compile(&profile, Egress::Allow).unwrap().unwrap();
    assert_eq!(paths(&compiled, "readwritePaths"), expected);
}

#[test]
fn mxc_policy_cargo_grants_survive_credential_home_aliases() {
    let mut profile = profile(SandboxMode::Strict);
    let home = path("cargo");
    let alias = if cfg!(windows) {
        PathBuf::from(r"\\?\C:\fixture\CARGO")
    } else {
        path("CARGO")
    };
    profile.deny_prefixes = vec![home.join("credentials"), alias.join("credentials")];
    let registry = home.join("registry");
    let git = home.join("git");
    let lock = home.join(".package-cache");
    profile.cache_roots.extend([registry.clone(), git.clone()]);
    profile.writable_files.push(lock.clone());

    let compiled = compile(&profile, Egress::Allow).unwrap().unwrap();
    assert_eq!(
        paths(&compiled, "readwritePaths"),
        BTreeSet::from([path("work"), path("temp"), registry, git, lock])
    );
}

/// A data store holding a worker checkout three levels down, a sibling at each
/// level, an exactly granted task file and a task directory with a grant inside.
fn denied_store_fixture() -> (tempfile::TempDir, PathBuf, PathBuf) {
    let root = tempfile::tempdir().unwrap();
    let store = root.path().join("store");
    let checkout = store.join("share/worktrees/checkout");
    for dir in [
        checkout.join("sub"),
        store.join("other"),
        store.join("share/sibling"),
        store.join("share/worktrees/peer"),
        store.join("tasks/io/temp"),
    ] {
        std::fs::create_dir_all(dir).unwrap();
    }
    std::fs::write(store.join("secret.txt"), "secret").unwrap();
    std::fs::write(store.join("command.ps1"), "script").unwrap();
    (root, store, checkout)
}

fn filesystem(rw: &[PathBuf], ro: &[PathBuf], denied: &[PathBuf]) -> Value {
    json!({"readwritePaths": rw, "readonlyPaths": ro, "deniedPaths": denied})
}

#[test]
fn mxc_policy_cwd_ancestors_deny_their_other_children_instead_of_themselves() {
    let (_root, store, checkout) = denied_store_fixture();
    let unrelated = path("home/.ssh");
    let mut policy = filesystem(
        &[checkout.clone(), store.join("tasks/io/temp")],
        &[checkout.join(".mcp.json"), store.join("command.ps1")],
        &[store.clone(), unrelated.clone()],
    );
    open_denied_ancestors(&mut policy, &checkout.join("sub"), &[]).unwrap();
    let denied: BTreeSet<PathBuf> = serde_json::from_value(policy["deniedPaths"].clone()).unwrap();
    // Everything beside the path down to the checkout stays denied, including
    // the task directory whose own grant sits beneath its deny, as before.
    assert_eq!(
        denied,
        BTreeSet::from([
            store.join("other"),
            store.join("secret.txt"),
            store.join("share/sibling"),
            store.join("share/worktrees/peer"),
            store.join("tasks"),
            unrelated,
        ])
    );
    assert_eq!(
        policy["readwritePaths"],
        json!([checkout, store.join("tasks/io/temp")])
    );
}

#[test]
fn mxc_policy_nested_linked_worktree_keeps_its_shared_git_exceptions() {
    let fixture = tempfile::tempdir().unwrap();
    let main = fixture.path().join("main");
    let checkout = main.join(".worktrees/linked");
    let sibling = main.join(".worktrees/other");
    let common = main.join(".git");
    let other_admin = common.join("worktrees/other");
    let writable = [
        checkout.clone(),
        common.join("objects"),
        common.join("refs"),
        common.join("logs"),
        common.join("worktrees/linked"),
    ];
    for dir in writable.iter().chain([&sibling, &other_admin]) {
        std::fs::create_dir_all(dir).unwrap();
    }
    let config = common.join("config");
    let main_files = [main.join("source.txt"), common.join("HEAD")];
    for file in main_files.iter().chain([&config]) {
        std::fs::write(file, "fixture").unwrap();
    }

    let mut profile = profile(SandboxMode::Strict);
    profile.writable_roots = writable.to_vec();
    profile.data_policy.deny.push(main);
    profile.data_policy.write_allow.extend(writable.clone());
    profile.data_policy.read_allow.push(config.clone());
    profile.write_deny.push(config.clone());
    let mut policy = compile(&profile, Egress::Allow).unwrap().unwrap();
    open_denied_ancestors(
        &mut policy["filesystem"],
        &checkout,
        &profile.writable_roots,
    )
    .unwrap();

    let expected_writes = writable
        .into_iter()
        .chain([profile.temp_dir])
        .collect::<BTreeSet<_>>();
    assert_eq!(paths(&policy, "readwritePaths"), expected_writes);
    assert_eq!(paths(&policy, "readonlyPaths"), BTreeSet::from([config]));
    assert_eq!(
        paths(&policy, "deniedPaths"),
        BTreeSet::from([
            main_files[0].clone(),
            main_files[1].clone(),
            sibling,
            other_admin
        ])
    );
}

/// Git looks at every folder on the way to its shared store, and a denied one
/// ends it. The main checkout lies elsewhere than the worker's own.
#[test]
fn mxc_policy_opens_the_way_to_the_shared_git_store_of_another_folder() {
    let fixture = tempfile::tempdir().unwrap();
    let main = fixture.path().join("Projekt Äpfel & Öl");
    let common = main.join(".git");
    let own = common.join("worktrees/task");
    let checkout = fixture.path().join("agents/task");
    let writable = [checkout.clone(), common.join("objects"), own.clone()];
    for dir in writable.iter().chain([&main.join("src")]) {
        std::fs::create_dir_all(dir).unwrap();
    }
    let source = main.join("source.txt");
    let index = common.join("index");
    let head = common.join("HEAD");
    for file in [&source, &index, &head] {
        std::fs::write(file, "fixture").unwrap();
    }
    let mut policy = filesystem(
        &writable,
        std::slice::from_ref(&head),
        std::slice::from_ref(&main),
    );
    open_denied_ancestors(&mut policy, &checkout, &writable).unwrap();
    let denied: BTreeSet<PathBuf> = serde_json::from_value(policy["deniedPaths"].clone()).unwrap();
    assert_eq!(denied, BTreeSet::from([main.join("src"), source, index]));
}

#[test]
fn mxc_policy_cwd_ancestors_stay_denied_when_the_rewrite_would_expose_them() {
    let (_root, store, checkout) = denied_store_fixture();
    // A broader grant would reach the ancestors once their deny is lifted.
    let broader = store.parent().unwrap().to_path_buf();
    for (rw, cwd) in [
        (vec![checkout.clone(), broader.clone()], checkout.clone()),
        // A working directory outside every grant, or a grant with no denied
        // ancestor, leaves the policy as compiled.
        (vec![checkout.clone()], store.join("other")),
        (vec![broader.clone()], broader.clone()),
    ] {
        let original = filesystem(&rw, &[], &[store.clone()]);
        let mut policy = original.clone();
        open_denied_ancestors(&mut policy, &cwd, &[]).unwrap();
        assert_eq!(policy, original, "{}", cwd.display());
    }
}

/// A runner's saved tool outputs: the command reads its own session's folder,
/// and the folder of all sessions around it stays closed at every level.
#[test]
fn mxc_policy_opens_only_the_own_folder_of_saved_outputs() {
    let outputs = path("data/tool-outputs");
    let own = outputs.join("runner-a/own");
    for mode in [
        SandboxMode::Credentials,
        SandboxMode::Standard,
        SandboxMode::Strict,
    ] {
        let mut profile = profile(mode);
        profile.data_policy.deny.push(outputs.clone());
        profile.data_policy.read_allow.push(own.clone());
        let compiled = compile(&profile, Egress::Allow).unwrap().unwrap();
        assert_eq!(
            paths(&compiled, "readonlyPaths"),
            BTreeSet::from([own.clone()])
        );
        assert_eq!(
            paths(&compiled, "deniedPaths"),
            BTreeSet::from([outputs.clone()])
        );
        assert!(!paths(&compiled, "readwritePaths").contains(&own));
    }
}
