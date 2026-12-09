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
fn mxc_policy_worker_controls_stay_readonly_in_private_checkout() {
    let checkout = path("private/worktree");
    let expected = [
        checkout.join(".git/config"),
        checkout.join(".cortexkit/aft.jsonc"),
        checkout.join(".mcp.json"),
    ];
    let credential = checkout.join("credential");
    let ungranted = path("private/other");
    for mode in [SandboxMode::Standard, SandboxMode::Strict] {
        let mut profile = profile(mode);
        profile.writable_roots.push(checkout.clone());
        profile.write_deny.extend(expected.clone());
        profile
            .write_deny
            .extend([credential.clone(), ungranted.clone()]);
        profile.read_deny.push(credential.clone());
        profile.data_policy.deny.push(path("private"));
        profile.data_policy.write_allow.push(checkout.clone());
        profile.data_policy.read_allow.push(checkout.clone());
        profile.worker_jail = true;

        let compiled = compile(&profile, Egress::Allow).unwrap().unwrap();
        assert!(paths(&compiled, "readwritePaths").contains(&checkout));
        assert_eq!(
            paths(&compiled, "readonlyPaths"),
            BTreeSet::from(expected.clone())
        );
        assert_eq!(
            paths(&compiled, "deniedPaths"),
            BTreeSet::from([path("private"), credential.clone()])
        );

        profile.worker_jail = false;
        let compiled = compile(&profile, Egress::Allow).unwrap().unwrap();
        assert!(paths(&compiled, "readonlyPaths").is_empty());

        profile.worker_jail = true;
        profile.data_policy.read_allow.clear();
        let compiled = compile(&profile, Egress::Allow).unwrap().unwrap();
        assert!(paths(&compiled, "readonlyPaths").is_empty());
    }
}

#[test]
fn mxc_policy_cargo_credentials_are_denied_without_losing_the_two_caches() {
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
    let compiled = compile(&profile, Egress::Allow).unwrap().unwrap();
    assert_eq!(
        paths(&compiled, "readwritePaths"),
        BTreeSet::from([path("work"), path("temp"), registry, git])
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
            alias
        ])
    );
}
