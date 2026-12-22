use super::*;
use crate::local_secret::{helper::Listener, refusal::Program};
use std::sync::Arc;

fn listener(parent: &Path) -> Listener {
    Listener::bind(
        parent,
        Program::Ssh,
        Arc::new(|_, _| Ok(())),
        Arc::new(|_| Box::pin(async { Ok(()) })),
    )
    .unwrap()
}

#[test]
fn local_secret_registration_preserves_native_host_and_refused_plans() {
    // Keep socket names below sockaddr_un's limit even on macOS.
    let root = tempfile::tempdir_in(if cfg!(target_os = "macos") {
        "/private/tmp"
    } else {
        "/tmp"
    })
    .unwrap();
    let helper = listener(root.path());
    let bundle = root.path().join("ca.pem");
    std::fs::write(&bundle, "test CA").unwrap();
    let bundle = bundle.canonicalize().unwrap();
    for mode in [SandboxMode::Strict, SandboxMode::Standard, SandboxMode::Off] {
        let mut profile = SandboxProfile::build(
            vec![],
            vec![],
            vec![],
            vec![],
            vec![],
            vec![],
            vec![],
            root.path().to_owned(),
        )
        .unwrap();
        profile.mode = mode;
        let mut plan = SpawnPlan::launcher_for_test(profile, PathBuf::from("/aft"));
        plan.enable_local_secret_helper(&helper).unwrap();
        plan.enable_local_secret_proxy(45678, &bundle).unwrap();
        let SpawnPlan::Launcher {
            profile,
            launcher_path,
            ..
        } = &plan
        else {
            panic!("native tier changed")
        };
        assert_eq!(profile.mode, mode);
        assert_eq!(launcher_path, Path::new("/aft"));
        let local = profile.local_secret.as_ref().unwrap();
        assert_eq!(
            local.helper_socket.as_deref(),
            Some(helper.endpoint().canonicalize().unwrap().as_path())
        );
        assert_eq!(local.proxy.as_ref().unwrap().port, 45678);
        assert_eq!(local.proxy.as_ref().unwrap().ca_bundle, bundle);
        assert!(profile.read_allow.contains(&bundle));
        assert!(profile.data_policy.read_allow.contains(&bundle));
        assert!(profile.write_deny_nested.contains(&bundle));
        let revalidated = profile.clone().canonicalize_for_launch().unwrap();
        assert_eq!(revalidated.mode, mode);
        assert_eq!(revalidated.local_secret, profile.local_secret);
    }
    for mut plan in [
        SpawnPlan::Unsandboxed,
        SpawnPlan::Unenforced {
            mode: SandboxMode::Standard,
            worker_gh_fence: false,
        },
        SpawnPlan::Host {
            shell_path: PathBuf::from("/bin/sh"),
            environment: ChildEnvironment::new(),
        },
    ] {
        let before = plan.clone();
        plan.enable_local_secret_helper(&helper).unwrap();
        plan.enable_local_secret_proxy(45678, &bundle).unwrap();
        assert_eq!(plan, before);
    }
    let mut refused = SpawnPlan::refused_for_test("sandbox_unavailable");
    let before = refused.clone();
    assert!(refused.enable_local_secret_helper(&helper).is_err());
    assert!(refused.enable_local_secret_proxy(45678, &bundle).is_err());
    assert_eq!(refused, before);
}

#[test]
fn local_secret_files_are_readable_but_not_writable_at_every_level() {
    use crate::sandbox_spawn::native_profile::{native_profile, optional_rules, NativeBackend};
    let root = tempfile::tempdir().unwrap();
    let file = root.path().canonicalize().unwrap().join("known_hosts");
    std::fs::write(&file, "").unwrap();
    for mode in [
        SandboxMode::Strict,
        SandboxMode::Standard,
        SandboxMode::Credentials,
    ] {
        let mut profile = SandboxProfile::build(
            vec![],
            vec![],
            vec![],
            vec![],
            vec![],
            vec![],
            vec![],
            root.path().to_owned(),
        )
        .unwrap();
        profile.mode = mode;
        profile.linux_mounts = Some(Default::default());
        let mut plan = SpawnPlan::launcher_for_test(profile, PathBuf::from("/aft"));
        assert!(plan.local_secret_closes_ssh_folder());
        plan.enable_local_secret_proxy(45678, &file).unwrap();
        let before = plan.clone();
        plan.enable_local_secret_files([file.as_path()]).unwrap();
        assert_ne!(plan, before);
        let SpawnPlan::Launcher { mut profile, .. } = plan else {
            unreachable!()
        };
        profile.local_secret.as_mut().unwrap().proxy = None;
        let profile = profile.canonicalize_for_launch().unwrap();
        let rules = optional_rules(&profile, NativeBackend::Seatbelt).unwrap();
        assert_eq!(rules.read_only_files, [file.clone()], "{mode}");
        let linux = native_profile(&profile, NativeBackend::Linux).unwrap();
        assert!(linux.read_allow.contains(&file), "{mode}");
        assert!(linux.data_policy.read_allow.contains(&file), "{mode}");
        assert!(linux.write_deny_nested.contains(&file), "{mode}");
        // This level doesn't hide AFT's storage, so only a mount protects the file.
        assert_eq!(
            linux.linux_mounts.unwrap().read_only.contains(&file),
            mode == SandboxMode::Credentials,
            "{mode}"
        );
    }
    let mut unsandboxed = SpawnPlan::Unsandboxed;
    assert!(!unsandboxed.local_secret_closes_ssh_folder());
    unsandboxed
        .enable_local_secret_files([file.as_path()])
        .unwrap();
    assert_eq!(unsandboxed, SpawnPlan::Unsandboxed);
}

#[test]
fn only_linux_shows_the_listed_files_as_the_users_own() {
    use crate::sandbox_spawn::native_profile::{optional_rules, NativeBackend};
    let root = tempfile::tempdir().unwrap();
    let mut profile = SandboxProfile::build(
        vec![],
        vec![],
        vec![],
        vec![],
        vec![],
        vec![],
        vec![],
        root.path().to_owned(),
    )
    .unwrap();
    let rules = |profile: &SandboxProfile, backend| optional_rules(profile, backend).unwrap();
    profile.linux_mounts = Some(Default::default());
    let plain = rules(&profile, NativeBackend::Linux);
    assert!(plain.user_owned_files.is_empty());
    let files = vec![PathBuf::from("/usr/lib/proxy.conf")];
    profile.linux_mounts.as_mut().unwrap().user_owned_files = files.clone();
    let mut expected = plain.clone();
    expected.user_owned_files = files;
    assert_eq!(rules(&profile, NativeBackend::Linux), expected);
    assert!(rules(&profile, NativeBackend::Seatbelt)
        .user_owned_files
        .is_empty());
}

#[cfg(target_os = "macos")]
#[test]
fn local_secret_proxy_cannot_reopen_a_protected_loopback_port() {
    let root = tempfile::tempdir().unwrap();
    let bundle = root.path().join("ca.pem");
    std::fs::write(&bundle, "test CA").unwrap();
    let mut profile = SandboxProfile::build(
        vec![],
        vec![],
        vec![],
        vec![],
        vec![],
        vec![],
        vec![],
        root.path().to_owned(),
    )
    .unwrap();
    profile.loopback_tcp_connect_deny = vec![45678];
    let mut plan = SpawnPlan::launcher_for_test(profile, PathBuf::from("/aft"));
    let before = plan.clone();
    assert!(plan.enable_local_secret_proxy(45678, &bundle).is_err());
    assert_eq!(plan, before);
}
