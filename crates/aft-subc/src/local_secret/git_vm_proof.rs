use super::*;
use crate::bash_background::secrets::RuntimeForTest as Runtime;
use crate::bash_background::{
    persistence::allocate_task_layout, BashShell, BgTaskRegistry, HardKill, TaskSlot,
};
use crate::local_secret::trusted_binary::verify_path;
use crate::sandbox_spawn::{self, SpawnPlan};
use crate::secret::SecretScope;
use aft_engine::test_bridge::bash_remote::{PreparedTaskTestExt, SpawnPlanTestExt};
use aft_net::secret_proxy::TestObservation;
use base64::Engine as _;
use bytes::Bytes;
use http_body_util::{BodyExt, Full};
use hyper::header::HeaderValue;
use hyper::{body::Incoming, Request, Response, StatusCode};
use std::collections::HashMap;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::Duration;
use tokio::io::AsyncWriteExt as _;

type Body = http_body_util::combinators::UnsyncBoxBody<Bytes, std::io::Error>;

fn full(bytes: Bytes) -> Body {
    Full::new(bytes)
        .map_err(|never| match never {})
        .boxed_unsync()
}

const GIT: &str = "/usr/bin/git";
const TOKEN_WINDOW: usize = K1.len();

struct Backend {
    root: std::path::PathBuf,
    uid: u32,
    protected_requests: AtomicUsize,
    live_git_checks: AtomicUsize,
}

impl Backend {
    async fn serve(&self, request: Request<Incoming>) -> Response<Body> {
        let (parts, incoming) = request.into_parts();
        let path = parts.uri.path();
        let protected = path.starts_with("/org/repo.git/");
        let public = path.starts_with("/org/public.git/");
        if !protected && !public {
            return status_response(StatusCode::NOT_FOUND);
        }
        let header = parts.headers.get("authorization");
        let expected = base64::engine::general_purpose::STANDARD.encode([b"alice:", K1].concat());
        let expected_header = format!("Basic {expected}");
        if protected && header.and_then(|h| h.to_str().ok()) != Some(expected_header.as_str()) {
            let mut response = status_response(StatusCode::UNAUTHORIZED);
            response.headers_mut().insert(
                "www-authenticate",
                HeaderValue::from_static("Basic realm=proof"),
            );
            return response;
        }
        if protected {
            self.protected_requests.fetch_add(1, Ordering::Relaxed);
            assert_token_absent_from_live_processes(self.uid, &expected);
            self.live_git_checks.fetch_add(1, Ordering::Relaxed);
        } else {
            assert!(
                header.is_none(),
                "public Git request received authorization"
            );
        }
        let bytes = incoming.collect().await.unwrap().to_bytes();
        let mut command = tokio::process::Command::new(GIT);
        command
            .arg("http-backend")
            .current_dir(&self.root)
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("GIT_PROJECT_ROOT", &self.root)
            .env("GIT_HTTP_EXPORT_ALL", "1")
            .env("REQUEST_METHOD", parts.method.as_str())
            .env("PATH_INFO", path)
            .env("QUERY_STRING", parts.uri.query().unwrap_or_default())
            .env("CONTENT_LENGTH", bytes.len().to_string())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        for (header, variable) in [
            ("content-type", "CONTENT_TYPE"),
            ("git-protocol", "HTTP_GIT_PROTOCOL"),
        ] {
            if let Some(value) = parts.headers.get(header) {
                command.env(variable, value.to_str().unwrap());
            }
        }
        if protected {
            command.env("REMOTE_USER", "alice");
        }
        let mut child = command.spawn().unwrap();
        let input = child.stdin.take().unwrap();
        let (written, output) = tokio::join!(
            async move {
                let mut input = input;
                input.write_all(&bytes).await
            },
            child.wait_with_output()
        );
        written.unwrap();
        let output = output.unwrap();
        assert!(
            output.status.success(),
            "git http-backend failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        cgi_response(&output.stdout)
    }
}

fn status_response(status: StatusCode) -> Response<Body> {
    let mut response = Response::new(full(Bytes::new()));
    *response.status_mut() = status;
    response
}

fn cgi_response(output: &[u8]) -> Response<Body> {
    let split = output
        .windows(4)
        .position(|bytes| bytes == b"\r\n\r\n")
        .unwrap();
    let mut response = Response::new(full(Bytes::copy_from_slice(&output[split + 4..])));
    for line in std::str::from_utf8(&output[..split]).unwrap().split("\r\n") {
        let (name, value) = line.split_once(':').unwrap();
        if name.eq_ignore_ascii_case("status") {
            *response.status_mut() = value.trim().split_once(' ').unwrap().0.parse().unwrap();
        } else {
            response.headers_mut().append(
                hyper::header::HeaderName::from_bytes(name.as_bytes()).unwrap(),
                HeaderValue::from_str(value.trim()).unwrap(),
            );
        }
    }
    response
}

fn assert_token_absent(bytes: &[u8], auth: &str) {
    assert!(
        !bytes.windows(TOKEN_WINDOW).any(|window| window == K1),
        "fixture token leaked"
    );
    assert!(
        !bytes
            .windows(auth.len())
            .any(|window| window == auth.as_bytes()),
        "encoded fixture token leaked"
    );
}

fn assert_token_absent_from_live_processes(uid: u32, auth: &str) {
    use std::os::unix::fs::MetadataExt as _;
    let mut remote_helper_seen = false;
    for entry in std::fs::read_dir("/proc").unwrap().flatten() {
        let path = entry.path();
        if entry.file_name().to_string_lossy().parse::<u32>().is_err()
            || !entry.metadata().is_ok_and(|metadata| metadata.uid() == uid)
        {
            continue;
        }
        let Ok(args) = std::fs::read(path.join("cmdline")) else {
            continue;
        };
        assert_token_absent(&args, auth);
        if args
            .split(|byte| *byte == 0)
            .next()
            .is_some_and(|arg| arg.ends_with(b"git-remote-https"))
        {
            let env =
                std::fs::read(path.join("environ")).expect("read live Git helper environment");
            assert_token_absent(&env, auth);
            remote_helper_seen = true;
        }
    }
    assert!(remote_helper_seen, "no live Git HTTPS helper to inspect");
}

fn git(root: &Path, args: &[&str]) -> String {
    let result = Command::new(GIT)
        .current_dir(root)
        .args(args)
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .output()
        .unwrap();
    assert!(
        result.status.success(),
        "git fixture setup failed: {}",
        String::from_utf8_lossy(&result.stderr)
    );
    String::from_utf8(result.stdout).unwrap().trim().to_owned()
}

fn seed(root: &Path) -> String {
    std::fs::create_dir(root.join("org")).unwrap();
    git(root, &["init", "-q", "-b", "main", "seed"]);
    let seed = root.join("seed");
    std::fs::write(seed.join("proof.txt"), b"initial proof\n").unwrap();
    git(&seed, &["add", "proof.txt"]);
    commit(&seed, "initial proof");
    for path in ["org/public.git", "org/repo.git"] {
        git(root, &["clone", "-q", "--bare", "seed", path]);
    }
    git(
        &root.join("org/repo.git"),
        &["config", "http.receivepack", "true"],
    );
    git(&seed, &["rev-parse", "HEAD"])
}

fn commit(root: &Path, message: &str) {
    git(
        root,
        &[
            "-c",
            "user.name=VM Proof",
            "-c",
            "user.email=proof@example.test",
            "-c",
            "commit.gpgsign=false",
            "commit",
            "-qm",
            message,
        ],
    );
}

async fn run_git_task(
    root: &Path,
    server: &Server,
    scope: SecretScope,
    sources: GitSourcesForTest,
    remote_https: &crate::local_secret::trusted_binary::TrustedBinary,
    command: String,
) {
    let config = ProxyConfig {
        vault: Arc::new(crate::secret::UnavailableVault),
        authorization_scope: scope.clone(),
        lifetime_scope: scope.clone(),
        scanned_labels: Vec::new(),
        consent_context: None,
        forbidden_loopback_ports: Vec::new(),
        test_https_port: Some(server.address.port()),
        approval_clock: None,
        origin: "git-vm-proof".into(),
    };
    let local =
        LocalDelivery::new(Some(remote_https.clone())).with_sources(Some(Arc::new(sources)));
    let proxy =
        SecretProxy::start_local_for_test(config, server.client_tls.clone(), local).unwrap();
    let proxy_state = proxy.test_upstream("localhost", server.address);
    let root = root.to_owned();
    tokio::task::spawn_blocking(move || {
        let registry = BgTaskRegistry::default();
        let storage = root.join("aft-tasks");
        let session = "git-vm-proof";
        let task = allocate_task_layout(&storage, session).unwrap();
        let env = HashMap::from([
            ("PATH".into(), "/usr/bin:/bin".into()),
            ("HOME".into(), root.display().to_string()),
            ("GIT_CONFIG_NOSYSTEM".into(), "1".into()),
            ("NO_PROXY".into(), String::new()),
            ("no_proxy".into(), String::new()),
        ]);
        let shell = Path::new("/bin/bash");
        let prepared = sandbox_spawn::prepare_local_secret_payload_for_test(
            &task,
            command.as_bytes(),
            &root,
            shell,
            &sandbox_spawn::approved_payload_environment(&env, &root),
        )
        .unwrap();
        let bundle = task.paths.control_dir.join("git-trust.pem");
        std::fs::write(&bundle, proxy.ca_pem()).unwrap();
        prepared.set_secret_runtime(Runtime::local_for_https_proof(proxy, bundle, scope));
        let id = registry
            .spawn_with_shell_in_slot(
                SpawnPlan::Unsandboxed.with_prepared_task(prepared),
                &command,
                BashShell::Bash,
                shell.into(),
                session.into(),
                root.clone(),
                env,
                HardKill::After(Duration::from_secs(30)),
                None,
                storage,
                TaskSlot::Foreground,
                false,
                false,
                Some(root.clone()),
            )
            .unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(35);
        loop {
            let status = registry
                .status(&id, session, Some(&root), Some(&root), 8192)
                .unwrap();
            if status.info.status.is_terminal() {
                let auth =
                    base64::engine::general_purpose::STANDARD.encode([b"alice:", K1].concat());
                assert_token_absent(status.output_preview.as_bytes(), &auth);
                for path in [&task.paths.stdout, &task.paths.stderr, &task.paths.json] {
                    assert_token_absent(&std::fs::read(path).unwrap(), &auth);
                }
                assert_eq!(
                    status.exit_code,
                    Some(0),
                    "{command}: {}\nProxy refusals: {:?}",
                    status.output_preview,
                    proxy_state.refusals(),
                );
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "Git proof task timed out: {command}"
            );
            std::thread::sleep(Duration::from_millis(25));
        }
    })
    .await
    .unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn local_proxy_git_and_curl_authentication() {
    use std::os::unix::process::CommandExt as _;

    let root = tempfile::tempdir().unwrap();
    let initial = seed(root.path());
    let backend = Arc::new(Backend {
        root: root.path().to_owned(),
        uid: unsafe { libc::geteuid() },
        protected_requests: AtomicUsize::new(0),
        live_git_checks: AtomicUsize::new(0),
    });
    let server = Server::with_upstream(
        "proof-h1",
        Some(Arc::new(move |request| {
            let backend = backend.clone();
            Box::pin(async move { backend.serve(request).await })
        })),
    )
    .await;
    let port = server.address.port();
    let repo_url = format!("https://localhost:{port}/org/public.git");
    let refs_url = format!("{repo_url}/info/refs?service=git-upload-pack");
    for (mode, expected_refusals) in [
        ("git-default", &["proxy_auth_missing"][..]),
        ("curl", &["proxy_auth_missing"][..]),
        ("wrong-password", &["proxy_auth"][..]),
        ("git-managed", &[][..]),
    ] {
        let scope = scope("git-proxy-authentication");
        let proxy = SecretProxy::start_local_for_test(
            ProxyConfig {
                vault: Arc::new(crate::secret::UnavailableVault),
                authorization_scope: scope.clone(),
                lifetime_scope: scope.clone(),
                scanned_labels: Vec::new(),
                consent_context: None,
                forbidden_loopback_ports: Vec::new(),
                test_https_port: Some(port),
                approval_clock: None,
                origin: "git-proxy-authentication".into(),
            },
            server.client_tls.clone(),
            LocalDelivery::new(None),
        )
        .unwrap();
        let state = proxy.test_upstream("localhost", server.address);
        let bundle = root.path().join(format!("{mode}.pem"));
        std::fs::write(&bundle, proxy.ca_pem()).unwrap();

        // Keep the caller in a separate, parked session until the proxy is armed.
        let mut command = Command::new("/bin/sh");
        command
            .args(["-c", "read -r ready && exec \"$@\"", "proxy-client"])
            .current_dir(root.path())
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("HOME", root.path())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        unsafe {
            command.pre_exec(|| {
                if libc::setsid() < 0 {
                    Err(std::io::Error::last_os_error())
                } else {
                    Ok(())
                }
            });
        }
        let proxy_url = proxy.proxy_url();
        match mode {
            "git-default" | "git-managed" => {
                command
                    .args([GIT, "ls-remote", &repo_url])
                    .env("GIT_CONFIG_NOSYSTEM", "1");
                if mode == "git-managed" {
                    let runtime = Runtime::local_for_https_proof(proxy, bundle, scope);
                    runtime
                        .lock()
                        .unwrap()
                        .configure_command_for_test(&mut command);
                    verify_auth_client(
                        command,
                        |pid| runtime.lock().unwrap().arm_for_test(pid).unwrap(),
                        mode,
                        &initial,
                    )
                    .await;
                    assert_proxy_auth_refusals(&state, expected_refusals);
                    continue;
                }
                command
                    .env("GIT_CONFIG_COUNT", "2")
                    .env("GIT_CONFIG_KEY_0", "http.proxy")
                    .env("GIT_CONFIG_VALUE_0", proxy_url.as_str())
                    .env("GIT_CONFIG_KEY_1", "http.sslCAInfo")
                    .env("GIT_CONFIG_VALUE_1", &bundle);
            }
            _ => {
                command
                    .args(["/usr/bin/curl", "--silent", "--show-error", "--fail"])
                    .arg("--cacert")
                    .arg(&bundle)
                    .arg(&refs_url);
                if mode == "curl" {
                    command
                        .arg("--proxy-anyauth")
                        .env("https_proxy", proxy_url.as_str());
                } else {
                    command
                        .args(["--proxy-basic", "--write-out", "%{http_connect}"])
                        .env(
                            "https_proxy",
                            Zeroizing::new(proxy_url.replacen('@', "-wrong@", 1)).as_str(),
                        );
                }
            }
        }
        verify_auth_client(
            command,
            |pid| proxy.arm_command(pid).unwrap(),
            mode,
            &initial,
        )
        .await;
        assert_proxy_auth_refusals(&state, expected_refusals);
    }
}

async fn verify_auth_client(command: Command, arm: impl FnOnce(u32), mode: &str, initial: &str) {
    let mut child = tokio::process::Command::from(command)
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    arm(child.id().unwrap());
    child
        .stdin
        .take()
        .unwrap()
        .write_all(b"ready\n")
        .await
        .unwrap();
    let output = tokio::time::timeout(Duration::from_secs(15), child.wait_with_output())
        .await
        .expect("proxy authentication client timed out")
        .unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    if mode == "wrong-password" {
        assert!(!output.status.success());
        assert_eq!(stdout, "407");
    } else {
        assert!(
            output.status.success(),
            "{mode}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(stdout.contains(initial), "{mode}: initial ref not returned");
    }
}

fn assert_proxy_auth_refusals(state: &TestObservation, expected: &[&str]) {
    let refusals = state.refusals();
    assert_eq!(refusals.len(), expected.len(), "{refusals:?}");
    for (line, code) in refusals.iter().zip(expected) {
        assert!(line.contains(&format!("reason={code} ")), "{line}");
        assert!(!line.contains("wrong-password"));
        assert!(state.omits_proxy_credential(line));
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "only the marked disposable Ubuntu VM bundle runs system Git HTTPS"]
async fn real_git_https_clone_and_push_proof() {
    super::super::approval::install_shell_provider();
    assert!(Path::new("/etc/aft-disposable-vm").is_file());
    assert!(!Path::new("/run/motor").is_dir());
    assert!(std::env::var_os("MOTOR_CALLER_WORKSPACE").is_none());
    let uid = unsafe { libc::geteuid() };
    assert_ne!(uid, 0, "the VM wrapper must drop to its throwaway user");
    let home = std::env::var_os("AFT_GIT_HTTPS_PROOF_DIR")
        .expect("guarded script supplies a private home");
    let root = tempfile::tempdir_in(home).unwrap();
    let root_path = root.path();
    let initial = seed(root_path);
    let backend = Arc::new(Backend {
        root: root_path.to_owned(),
        uid,
        protected_requests: AtomicUsize::new(0),
        live_git_checks: AtomicUsize::new(0),
    });
    let handler = backend.clone();
    let server = Server::with_upstream(
        "proof-h1",
        Some(Arc::new(move |request| {
            let handler = handler.clone();
            Box::pin(async move { handler.serve(request).await })
        })),
    )
    .await;

    let scope = scope("git-https-vm-proof");
    let context = approval::Context {
        stamp: scope.stamp().clone(),
        project_root: root_path.to_owned(),
        session: "git-vm-proof".into(),
        task_id: None,
        approval_waits: None,
        argv: Vec::new(),
        workdir: root_path.display().to_string(),
        purpose: String::new(),
    };
    let db = Arc::new(crate::db::DbMutex::new(
        crate::db::open(&root_path.join("aft.db")).unwrap(),
    ));
    let vault = Arc::new(VaultCalls::default());
    let cards = Arc::new(Cards {
        requests: StdMutex::new(Vec::new()),
        vault: vault.clone(),
        choice: "hour",
    });
    let helper = Arc::new(Helper {
        password: StdMutex::new(K1.to_vec()),
        before_fill: StdMutex::new(None),
        configured: true,
        empty: false,
        calls: AtomicUsize::new(0),
        cards: cards.clone(),
    });
    let (_lost, live) = tokio::sync::watch::channel(false);
    let make_sources = || {
        GitSourcesForTest::for_test(
            context.clone(),
            db.clone(),
            cards.clone(),
            vault.clone(),
            Some(helper.clone()),
            live.clone(),
        )
    };
    let exec_path = git(root_path, &["--exec-path"]);
    let remote = Path::new(&exec_path).join("git-remote-https");
    let remote_https = verify_path(
        &remote,
        uid,
        &[],
        crate::local_secret::refusal::Program::Git,
    )
    .unwrap();

    let port = server.address.port();
    run_git_task(
        root_path,
        &server,
        scope.clone(),
        make_sources(),
        &remote_https,
        format!("{GIT} clone -q https://localhost:{port}/org/public.git public-clone"),
    )
    .await;
    assert_eq!(
        git(&root_path.join("public-clone"), &["rev-parse", "HEAD"]),
        initial
    );
    assert_eq!(cards.requests.lock().unwrap().len(), 0);
    assert_eq!(helper.calls.load(Ordering::SeqCst), 0);
    assert!(vault.calls.lock().unwrap().is_empty());
    println!("git HTTPS proof: public clone matched the ref without approval");

    run_git_task(
        root_path,
        &server,
        scope.clone(),
        make_sources(),
        &remote_https,
        format!("{GIT} clone -q https://localhost:{port}/org/repo.git private-clone"),
    )
    .await;
    let clone = root_path.join("private-clone");
    assert_eq!(git(&clone, &["rev-parse", "HEAD"]), initial);
    assert_eq!(cards.requests.lock().unwrap().len(), 1);
    assert_eq!(helper.calls.load(Ordering::SeqCst), 1);
    println!("git HTTPS proof: authenticated clone matched the ref with one approval");

    std::fs::write(clone.join("proof.txt"), b"pushed proof\n").unwrap();
    git(&clone, &["add", "proof.txt"]);
    commit(&clone, "push proof");
    let pushed = git(&clone, &["rev-parse", "HEAD"]);
    run_git_task(
        root_path,
        &server,
        scope,
        make_sources(),
        &remote_https,
        format!("{GIT} -C private-clone push origin HEAD:refs/heads/main"),
    )
    .await;
    assert_eq!(
        git(
            &root_path.join("org/repo.git"),
            &["rev-parse", "refs/heads/main"]
        ),
        pushed
    );
    assert_eq!(cards.requests.lock().unwrap().len(), 2);
    assert_eq!(helper.calls.load(Ordering::SeqCst), 2);
    assert!(vault.calls.lock().unwrap().is_empty());
    println!("git HTTPS proof: push received its own approval and landed the commit");
    let protected = backend.protected_requests.load(Ordering::Relaxed);
    assert!(
        protected >= 4,
        "clone and push each need discovery and a POST"
    );
    assert_eq!(backend.live_git_checks.load(Ordering::Relaxed), protected);
    println!(
        "git HTTPS proof: no token in Git output, task logs, argv, or live Git helper environment"
    );
}
