use super::{native_profile, render_profile, NativeBackend, SandboxProfile};
use aft::config::SandboxMode;
use aft::local_secret::{helper::Listener, refusal::Program};
use aft::sandbox_profile::{LocalSecretProfile, LocalSecretProxy};
use std::path::Path;
use std::sync::Arc;

const REFUSAL: &str = "local secret delivery requires per-call Seatbelt socket and proxy policy";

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
fn helper_free_profile_render_matches_main_bytes() {
    let legacy = r#"{"v":7,"mode":"strict","worker_jail":false,"deny_prefixes":[],"data_policy":{"deny":[],"read_allow":[],"write_allow":[]},"writable_roots":[],"write_deny":[],"write_deny_nested":[],"read_allow":[],"read_allow_listed":[],"read_deny":[],"socket_deny":[],"cache_roots":[],"temp_dir":"/policy"}"#;
    let mut profile: SandboxProfile = serde_json::from_str(legacy).unwrap();
    assert_eq!(render_profile(&profile).unwrap(), "(version 1)\n(allow default)\n(deny file-write*)\n(allow file-write* (literal \"/dev/null\"))\n(allow file-write* (subpath \"/policy\"))\n(deny mach-lookup (global-name \"com.apple.SecurityServer\"))\n(deny mach-lookup (global-name \"com.apple.securityd.xpc\"))\n(deny mach-lookup (global-name \"com.apple.securityd.systemkeychain\"))\n");
    profile.mode = SandboxMode::Standard;
    assert_eq!(
        render_profile(&profile).unwrap(),
        "(version 1)\n(allow default)\n(deny mach-lookup (global-name \"com.apple.SecurityServer\"))\n(deny mach-lookup (global-name \"com.apple.securityd.xpc\"))\n(deny mach-lookup (global-name \"com.apple.securityd.systemkeychain\"))\n"
    );
}

#[test]
fn registered_listener_and_proxy_refuse_without_exact_resource_allows() {
    let root = tempfile::tempdir_in(if cfg!(target_os = "macos") {
        "/private/tmp"
    } else {
        "/tmp"
    })
    .unwrap();
    let helper = listener(root.path());
    let bundle = root.path().join("ca.pem");
    std::fs::write(&bundle, "CA").unwrap();
    let bundle = bundle.canonicalize().unwrap();
    let profile = SandboxProfile::build(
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
    let mut plan = aft::sandbox_spawn::SpawnPlan::Launcher {
        profile,
        launcher_path: "/aft".into(),
        task_launcher: None,
    };
    plan.enable_local_secret_helper(&helper).unwrap();
    let aft::sandbox_spawn::SpawnPlan::Launcher { mut profile, .. } = plan else {
        unreachable!()
    };
    let helper_socket = profile.local_secret.take().unwrap().helper_socket;
    let proxy = LocalSecretProxy {
        port: 45678,
        ca_bundle: bundle,
    };
    for mode in [
        SandboxMode::Strict,
        SandboxMode::Standard,
        SandboxMode::Credentials,
    ] {
        profile.mode = mode;
        // The shared renderer cannot grant just this socket or CA file while
        // denying sibling sockets, protected ports and writes to the CA.
        for (helper_socket, proxy) in [
            (helper_socket.clone(), None),
            (None, Some(proxy.clone())),
            (helper_socket.clone(), Some(proxy.clone())),
        ] {
            profile.local_secret = Some(LocalSecretProfile {
                helper_socket,
                proxy,
            });
            assert_eq!(render_profile(&profile).unwrap_err(), REFUSAL, "{mode}");
        }
    }
}

#[test]
fn local_secret_linux_does_not_drop_a_declared_loopback_deny() {
    let root = tempfile::tempdir().unwrap();
    let bundle = root.path().join("ca.pem");
    std::fs::write(&bundle, "CA").unwrap();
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
    profile.loopback_tcp_connect_deny = vec![45679];
    assert!(native_profile(&profile, NativeBackend::Linux).is_ok());
    profile.local_secret = Some(LocalSecretProfile {
        helper_socket: None,
        proxy: Some(LocalSecretProxy {
            port: 45678,
            ca_bundle: bundle,
        }),
    });
    assert_eq!(
        native_profile(&profile, NativeBackend::Linux).unwrap_err(),
        "local secret delivery cannot enforce the Linux loopback port policy"
    );
    profile.loopback_tcp_connect_deny.clear();
    assert!(native_profile(&profile, NativeBackend::Linux).is_ok());
}

#[cfg(target_os = "macos")]
#[test]
fn native_seatbelt_local_secret_refuses_without_exact_socket_proxy_and_ca_policy() {
    let root = tempfile::tempdir_in("/private/tmp").unwrap();
    let root_path = root.path().canonicalize().unwrap();
    let own = listener(&root_path);
    let other = listener(&root_path);
    let upstream_path = root_path.join("upstream.sock");
    let _upstream = std::os::unix::net::UnixListener::bind(&upstream_path).unwrap();
    let proxy = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let blocked = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let files = root_path.join("private");
    std::fs::create_dir(&files).unwrap();
    let ca = files.join("ca.pem");
    std::fs::write(&ca, "test CA").unwrap();
    std::fs::write(files.join("neighbor"), "private").unwrap();
    let mut profile = SandboxProfile::build(
        vec![files.clone()],
        vec![],
        vec![],
        vec![],
        vec![files],
        vec![upstream_path],
        vec![],
        root_path,
    )
    .unwrap();
    profile
        .loopback_tcp_connect_deny
        .push(blocked.local_addr().unwrap().port());
    profile.local_secret = Some(LocalSecretProfile {
        helper_socket: Some(own.endpoint().to_owned()),
        proxy: Some(LocalSecretProxy {
            port: proxy.local_addr().unwrap().port(),
            ca_bundle: ca,
        }),
    });
    assert!(other.endpoint().exists());
    let launcher = cortexkit_test_support::cargo_profile_dir_of(&std::env::current_exe().unwrap())
        .unwrap()
        .join("aft");
    for mode in [SandboxMode::Strict, SandboxMode::Standard] {
        profile.mode = mode;
        // Do not exec a child if Seatbelt cannot grant only the call's socket,
        // proxy port and CA, and keep the other endpoints and files protected.
        let output = std::process::Command::new(&launcher)
            .args(["sandbox-launch", "--profile-json"])
            .arg(serde_json::to_string(&profile).unwrap())
            .args(["--", "/bin/echo", "local-secret-seatbelt-ok"])
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(78), "{mode}: {output:?}");
        assert!(output.stdout.is_empty(), "{mode}: {output:?}");
        assert!(
            String::from_utf8_lossy(&output.stderr).contains(REFUSAL),
            "{mode}: {output:?}"
        );
    }
}
