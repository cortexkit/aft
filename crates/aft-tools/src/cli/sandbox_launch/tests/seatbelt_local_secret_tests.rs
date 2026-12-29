use super::{native_profile, render_profile, NativeBackend, SandboxProfile};
use aft::config::SandboxMode;
use aft::local_secret::{helper::Listener, refusal::Program};
use aft::sandbox_profile::{LocalSecretProfile, LocalSecretProxy};
use aft::sandbox_spawn::native_profile::optional_rules;
use cortexkit_sandbox::test_support::render_seatbelt_v2;
use std::path::Path;
use std::sync::Arc;

fn fixture_root() -> tempfile::TempDir {
    // Keep the entire socket path within Darwin's sockaddr_un limit.
    tempfile::Builder::new()
        .prefix("aftprobe")
        .tempdir_in(if cfg!(target_os = "macos") {
            "/private/tmp"
        } else {
            "/tmp"
        })
        .unwrap()
}

fn listener(parent: &Path) -> Listener {
    Listener::bind(
        parent,
        Program::Ssh,
        Arc::new(|_, _| Ok(())),
        Arc::new(|_| Box::pin(async { Ok(()) })),
    )
    .unwrap()
}

/// The one program that a sandboxed command can start outside its sandbox.
const PS_RULE: &str = "(allow process-exec (literal \"/bin/ps\") (with no-sandbox))\n";

#[test]
fn ordinary_profiles_add_only_the_app_launch_and_ps_rules_to_their_seatbelt_bytes() {
    let legacy = r#"{"v":7,"mode":"strict","worker_jail":false,"deny_prefixes":[],"data_policy":{"deny":[],"read_allow":[],"write_allow":[]},"writable_roots":[],"write_deny":[],"write_deny_nested":[],"read_allow":[],"read_allow_listed":[],"read_deny":[],"socket_deny":[],"cache_roots":[],"temp_dir":"/policy"}"#;
    let mut profile: SandboxProfile = serde_json::from_str(legacy).unwrap();
    let ordinary = |profile: &SandboxProfile| {
        let rules = optional_rules(profile, NativeBackend::Seatbelt).unwrap();
        let native = native_profile(profile, NativeBackend::Seatbelt).unwrap();
        (render_seatbelt_v2(&native, &rules, &[]).unwrap(), rules)
    };
    let mut expected = cortexkit_sandbox::SandboxOptionalRules::default();
    expected.deny_app_launch = true;
    expected.allow_ps = true;
    profile.temp_dir = std::env::temp_dir().canonicalize().unwrap();
    let base = render_profile(&profile).unwrap();
    assert_eq!(
        ordinary(&profile),
        (
            format!("{base}(deny lsopen)\n(deny appleevent-send)\n{PS_RULE}"),
            expected.clone()
        )
    );
    profile.temp_dir = "/policy".into();
    assert_eq!(render_profile(&profile).unwrap(), "(version 1)\n(allow default)\n(deny file-write*)\n(allow file-write* (literal \"/dev/null\"))\n(allow file-write* (subpath \"/policy\"))\n(deny mach-lookup (global-name \"com.apple.SecurityServer\"))\n(deny mach-lookup (global-name \"com.apple.securityd.xpc\"))\n(deny mach-lookup (global-name \"com.apple.securityd.systemkeychain\"))\n");
    profile.socket_deny.push("/protected.sock".into());
    profile.loopback_tcp_connect_deny.push(45679);
    for mode in [SandboxMode::Standard, SandboxMode::Credentials] {
        profile.mode = mode;
        assert_eq!(
            optional_rules(&profile, NativeBackend::Seatbelt).unwrap(),
            expected
        );
        assert_eq!(
            render_profile(&profile).unwrap(),
            "(version 1)\n(allow default)\n(deny network-outbound (path \"/protected.sock\"))\n(deny mach-lookup (global-name \"com.apple.SecurityServer\"))\n(deny mach-lookup (global-name \"com.apple.securityd.xpc\"))\n(deny mach-lookup (global-name \"com.apple.securityd.systemkeychain\"))\n",
            "{mode}"
        );
    }
}

#[test]
fn local_secret_seatbelt_v2_pins_ssh_and_git_rules() {
    use cortexkit_sandbox::NetworkPolicy;
    let root = fixture_root();
    let root = root.path().canonicalize().unwrap();
    let helper = listener(&root);
    let bundle = root.join("ca.pem");
    let protected = root.join("protected.sock");
    std::fs::write(&bundle, "CA").unwrap();
    let mut profile = SandboxProfile::build(
        vec![],
        vec![],
        vec![],
        vec![],
        vec![],
        vec![protected.clone()],
        vec![],
        root.clone(),
    )
    .unwrap();
    let helper_socket = Some(helper.endpoint().to_owned());
    let proxy = LocalSecretProxy {
        port: 45678,
        ca_bundle: bundle,
    };
    profile.loopback_tcp_connect_deny = vec![45679];
    let nested_deny = format!(
        "(deny network-outbound (require-all (remote unix-socket (path-regex #\"^{}/aft-secret-[^/]*/agent[.]sock$\")) (require-not (path \"{}\"))))\n",
        root.display(), helper.endpoint().display()
    );
    let socket_deny = format!(
        "(deny network-outbound (path \"{}\"))\n",
        protected.display()
    );
    let ca_rules = format!(
        "(allow file-read* (literal \"{0}\"))\n(deny file-write* (literal \"{0}\"))\n",
        proxy.ca_bundle.display()
    );
    for mode in [
        SandboxMode::Strict,
        SandboxMode::Standard,
        SandboxMode::Credentials,
    ] {
        profile.mode = mode;
        for (helper_socket, proxy) in [
            (helper_socket.clone(), None),
            (None, Some(proxy.clone())),
            (helper_socket.clone(), Some(proxy.clone())),
        ] {
            let ssh = helper_socket.is_some();
            let git = proxy.is_some();
            profile.secret_proxy = git;
            profile.local_secret = Some(LocalSecretProfile {
                helper_socket,
                proxy,
                ..Default::default()
            });
            let mut native = native_profile(&profile, NativeBackend::Seatbelt).unwrap();
            if git {
                native.network = NetworkPolicy::Off;
            }
            let rules = optional_rules(&profile, NativeBackend::Seatbelt).unwrap();
            let rendered = render_seatbelt_v2(&native, &rules, &[]).unwrap();
            assert_eq!(rendered.contains(&nested_deny), ssh, "{mode}: {rendered}");
            assert!(rendered.contains(&socket_deny), "{mode}: {rendered}");
            assert!(
                rendered.contains("(deny network-outbound (remote tcp \"localhost:45679\"))\n"),
                "{mode}: {rendered}"
            );
            assert_eq!(
                rendered.contains("(deny mach-priv-task-port)\n"),
                git && mode != SandboxMode::Credentials
            );
            assert_eq!(
                rendered.contains(
                    "(deny network*)\n(allow network-outbound (remote tcp \"localhost:45678\"))\n"
                ),
                git,
                "{mode}: {rendered}"
            );
            assert_eq!(rendered.ends_with(&ca_rules), git, "{mode}: {rendered}");
            assert!(
                rendered.contains("(deny lsopen)\n(deny appleevent-send)\n"),
                "{mode}: {rendered}"
            );
            assert_eq!(
                rendered.matches("no-sandbox").count(),
                1,
                "{mode}: {rendered}"
            );
            assert!(rendered.contains(PS_RULE), "{mode}: {rendered}");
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
        ..Default::default()
    });
    assert_eq!(
        native_profile(&profile, NativeBackend::Linux).unwrap_err(),
        "local secret delivery cannot enforce the Linux loopback port policy"
    );
    profile.loopback_tcp_connect_deny.clear();
    assert!(native_profile(&profile, NativeBackend::Linux).is_ok());
    let mut expected = cortexkit_sandbox::SandboxOptionalRules::default();
    expected.deny_app_launch = true;
    // Only the launcher's own option announces the agent's socket.
    expected.local_sockets = Some(vec![profile.temp_dir.clone()]);
    assert_eq!(
        optional_rules(&profile, NativeBackend::Linux).unwrap(),
        expected
    );
}

#[cfg(target_os = "macos")]
#[test]
fn native_seatbelt_local_secret_enforces_socket_proxy_and_ca_policy() {
    use std::fs::{self, OpenOptions};
    use std::net::{SocketAddr, TcpListener, TcpStream};
    use std::os::unix::net::{UnixListener, UnixStream};
    use std::process::Command;
    use std::time::Duration;

    const CASE: &str = "AFT_TEST_LOCAL_SECRET_SEATBELT_CASE";
    const TCP_OK: &str = "proxy=connected other-port=denied";
    const UNIX_OK: &str =
        "own-socket=connected sibling=denied sibling-alias=denied upstream=denied";
    const CA_OK: &str = "ca-read=allowed ca-write=denied neighbor-read=denied";
    let exe = std::env::current_exe().unwrap();
    let test = concat!(
        module_path!(),
        "::native_seatbelt_local_secret_enforces_socket_proxy_and_ca_policy"
    )
    .split_once("::")
    .unwrap()
    .1;

    if let Some(case) = std::env::var_os(CASE) {
        fn denied<T>(result: std::io::Result<T>) {
            let err = result.err().expect("operation was allowed");
            assert_eq!(err.kind(), std::io::ErrorKind::PermissionDenied, "{err}");
        }
        let value = |key| std::env::var(format!("{CASE}_{key}")).unwrap();
        let connect = |key| {
            let addr: SocketAddr = value(key).parse().unwrap();
            TcpStream::connect_timeout(&addr, Duration::from_secs(2))
        };
        connect("PROXY").unwrap();
        denied(connect("BLOCKED"));
        println!("{TCP_OK}");
        if case == "inherit" {
            UnixStream::connect(value("OWN")).unwrap();
            for key in ["SIBLING", "SIBLING_ALIAS", "UPSTREAM"] {
                denied(UnixStream::connect(value(key)));
            }
            println!("{UNIX_OK}");
            let ca = value("CA");
            assert_eq!(fs::read(&ca).unwrap(), b"test CA");
            denied(OpenOptions::new().append(true).open(&ca));
            denied(fs::read(value("NEIGHBOR")));
            println!("{CA_OK}");
        }
        return;
    }

    let root = fixture_root();
    let root_path = root.path().canonicalize().unwrap();
    let own = listener(&root_path);
    let other = listener(&root_path);
    let upstream_path = root_path.join("upstream.sock");
    let _upstream = UnixListener::bind(&upstream_path).unwrap();
    let proxy = TcpListener::bind("127.0.0.1:0").unwrap();
    let blocked = TcpListener::bind("127.0.0.1:0").unwrap();
    let files = root_path.join("private");
    fs::create_dir(&files).unwrap();
    let ca = files.join("ca.pem");
    let neighbor = files.join("neighbor");
    fs::write(&ca, "test CA").unwrap();
    fs::write(&neighbor, "private").unwrap();
    let mut profile = SandboxProfile::build(
        vec![files.clone()],
        vec![],
        vec![],
        vec![],
        vec![files],
        vec![upstream_path.clone()],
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
            ca_bundle: ca.clone(),
        }),
        ..Default::default()
    });
    let run = |cmd: &mut Command, case| {
        let alias = Path::new("/").join(other.endpoint().strip_prefix("/private").unwrap());
        let output = cmd
            .arg(&exe)
            .args(["--exact", test, "--nocapture"])
            .env(CASE, case)
            .env(
                format!("{CASE}_PROXY"),
                proxy.local_addr().unwrap().to_string(),
            )
            .env(
                format!("{CASE}_BLOCKED"),
                blocked.local_addr().unwrap().to_string(),
            )
            .env(format!("{CASE}_OWN"), own.endpoint())
            .env(format!("{CASE}_SIBLING"), other.endpoint())
            .env(format!("{CASE}_SIBLING_ALIAS"), alias)
            .env(format!("{CASE}_UPSTREAM"), &upstream_path)
            .env(format!("{CASE}_CA"), &ca)
            .env(format!("{CASE}_NEIGHBOR"), &neighbor)
            .output()
            .unwrap();
        assert!(output.status.success(), "{case}: {output:?}");
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(stdout.contains(TCP_OK), "{case}: {output:?}");
        if case == "inherit" {
            assert!(
                stdout.contains(UNIX_OK) && stdout.contains(CA_OK),
                "{case}: {output:?}"
            );
        }
        println!("{case}: {stdout}");
    };
    for mode in [
        SandboxMode::Strict,
        SandboxMode::Standard,
        SandboxMode::Credentials,
    ] {
        profile.mode = mode;
        println!("profile={mode}");
        run(launch_local_secret(&profile).arg("--"), "inherit");

        // AFT inherits the network. Test the same translated rules under the
        // shared renderer's Off policy, without an explicit deny for the other port.
        let mut native = native_profile(&profile, NativeBackend::Seatbelt).unwrap();
        native.network = cortexkit_sandbox::NetworkPolicy::Off;
        native.loopback_tcp_connect_deny.clear();
        let rules = optional_rules(&profile, NativeBackend::Seatbelt).unwrap();
        let rendered = root.path().join("network-off.sb");
        fs::write(&rendered, render_seatbelt_v2(&native, &rules, &[]).unwrap()).unwrap();
        run(
            Command::new("/usr/bin/sandbox-exec")
                .arg("-f")
                .arg(rendered),
            "off",
        );
    }
}

#[cfg(target_os = "macos")]
fn launch_local_secret(profile: &SandboxProfile) -> std::process::Command {
    let launcher = cortexkit_test_support::cargo_profile_dir_of(&std::env::current_exe().unwrap())
        .unwrap()
        .join("aft");
    let mut command = std::process::Command::new(launcher);
    command
        .args(["sandbox-launch", "--profile-json"])
        .arg(serde_json::to_string(profile).unwrap());
    command
}

#[cfg(target_os = "macos")]
#[test]
fn native_seatbelt_local_secret_unavailable_resources_refuse_before_exec() {
    let temp = fixture_root();
    let root = temp.path().canonicalize().unwrap();
    let mut profile = SandboxProfile::build(
        vec![],
        vec![],
        vec![],
        vec![],
        vec![],
        vec![],
        vec![],
        root.clone(),
    )
    .unwrap();
    let wrong_shape = root.join("not-a-call.sock");
    let _socket = std::os::unix::net::UnixListener::bind(&wrong_shape).unwrap();
    for (name, resources) in [
        (
            "missing-helper",
            LocalSecretProfile {
                helper_socket: Some(root.join("aft-secret-missing/agent.sock")),
                proxy: None,
                ..Default::default()
            },
        ),
        (
            "missing-ca",
            LocalSecretProfile {
                helper_socket: None,
                proxy: Some(LocalSecretProxy {
                    port: 45678,
                    ca_bundle: root.join("missing.pem"),
                }),
                ..Default::default()
            },
        ),
        (
            "invalid-scope",
            LocalSecretProfile {
                helper_socket: Some(wrong_shape),
                proxy: None,
                ..Default::default()
            },
        ),
    ] {
        profile.local_secret = Some(resources);
        let marker = root.join(name);
        let output = launch_local_secret(&profile)
            .arg("--failure-marker")
            .arg(&marker)
            .args(["--", "/bin/echo", "must-not-run"])
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(78), "{name}: {output:?}");
        assert!(output.stdout.is_empty(), "{name}: {output:?}");
        assert_eq!(
            std::fs::read(marker).unwrap(),
            b"sandbox_unavailable",
            "{name}"
        );
    }
}
