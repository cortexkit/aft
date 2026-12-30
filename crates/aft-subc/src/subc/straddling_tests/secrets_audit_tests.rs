use super::*;
use aft_engine::test_bridge::bash_remote::{
    BgTaskRegistryTestExt as _, LaunchTestExt as _, RuntimeTestExt as _,
};
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::AtomicBool;
use std::time::{Duration, Instant};

fn isolated(name: &str, run: impl FnOnce()) {
    if std::env::var("AFT_S4_AUDIT_CHILD").as_deref() == Ok(name) {
        run();
        return;
    }
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            &format!("{}::{name}", module_path!().split_once("::").unwrap().1),
            "--nocapture",
            "--test-threads=1",
        ])
        .env("AFT_S4_AUDIT_CHILD", name)
        .output()
        .unwrap();
    assert!(
        output.status.success() && String::from_utf8_lossy(&output.stdout).contains("1 passed"),
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

struct Fixture {
    root: tempfile::TempDir,
    _storage: tempfile::TempDir,
    ctx: Arc<AppContext>,
    vault: Arc<Vault>,
    seen: Arc<Mutex<Vec<String>>>,
    stop: Arc<AtomicBool>,
    server: Option<std::thread::JoinHandle<()>>,
    _launcher: Box<dyn std::any::Any>,
    tasks: Mutex<Vec<String>>,
    echo_key: Arc<AtomicBool>,
}
impl Fixture {
    fn new() -> Self {
        aft_base::platform_tls::install_default_provider();
        let root = tempfile::tempdir().unwrap();
        let storage = tempfile::tempdir().unwrap();
        let launcher = native_launcher(root.path());
        let key = rcgen::KeyPair::generate().unwrap();
        let mut params = rcgen::CertificateParams::new(vec![]).unwrap();
        params.distinguished_name = rcgen::DistinguishedName::new();
        params
            .distinguished_name
            .push(rcgen::DnType::CommonName, "AFT audit upstream CA");
        params.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
        params.key_usages = vec![rcgen::KeyUsagePurpose::KeyCertSign];
        let ca = params.self_signed(&key).unwrap();
        let leaf_key = rcgen::KeyPair::generate().unwrap();
        let leaf = rcgen::CertificateParams::new(vec!["localhost".into()])
            .unwrap()
            .signed_by(&leaf_key, &ca, &key)
            .unwrap();
        let tls = Arc::new(
            rustls::ServerConfig::builder()
                .with_no_client_auth()
                .with_single_cert(
                    vec![leaf.der().clone()],
                    rustls::pki_types::PrivatePkcs8KeyDer::from(leaf_key.serialize_der()).into(),
                )
                .unwrap(),
        );
        let pem = root.path().join("upstream.pem");
        std::fs::write(&pem, ca.pem()).unwrap();
        unsafe {
            std::env::set_var("SSL_CERT_FILE", &pem);
        }
        #[cfg(target_os = "macos")]
        {
            let mut roots = rustls::RootCertStore::empty();
            roots.add(ca.der().clone()).unwrap();
            set_upstream(
                rustls::ClientConfig::builder()
                    .with_root_certificates(roots)
                    .with_no_client_auth(),
            );
        }
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        listener.set_nonblocking(true).unwrap();
        let vault = Vault::new(listener.local_addr().unwrap().port());
        let seen = Arc::new(Mutex::new(Vec::new()));
        let stop = Arc::new(AtomicBool::new(false));
        let (seen_server, stopping) = (seen.clone(), stop.clone());
        let echo_key = Arc::new(AtomicBool::new(false));
        let echo_response = echo_key.clone();
        let server = std::thread::spawn(move || {
            while !stopping.load(Ordering::SeqCst) {
                let socket = match listener.accept() {
                    Ok((socket, _)) => socket,
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(10));
                        continue;
                    }
                    Err(error) => panic!("{error}"),
                };
                socket.set_nonblocking(false).unwrap();
                socket
                    .set_read_timeout(Some(Duration::from_secs(2)))
                    .unwrap();
                let mut stream = rustls::StreamOwned::new(
                    rustls::ServerConnection::new(tls.clone()).unwrap(),
                    socket,
                );
                let mut bytes = Vec::new();
                loop {
                    let mut byte = [0];
                    if stream.read_exact(&mut byte).is_err() {
                        break;
                    }
                    bytes.push(byte[0]);
                    if bytes.ends_with(b"\r\n\r\n") {
                        // Take the body too: closing with unread bytes would
                        // reset the connection and lose the answer.
                        let length = String::from_utf8_lossy(&bytes)
                            .to_ascii_lowercase()
                            .lines()
                            .find_map(|line| line.strip_prefix("content-length: ")?.parse().ok())
                            .unwrap_or(0);
                        let mut body = vec![0; length];
                        let _ = stream.read_exact(&mut body);
                        bytes.extend_from_slice(&body);
                        seen_server
                            .lock()
                            .unwrap()
                            .push(String::from_utf8(bytes).unwrap());
                        let body: &[u8] = if echo_response.load(Ordering::SeqCst) {
                            KEY
                        } else {
                            b"ok"
                        };
                        let _ = stream.write_all(format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len()).as_bytes());
                        let _ = stream.write_all(body);
                        let _ = stream.flush();
                        break;
                    }
                }
            }
        });
        let ctx = Arc::new(context(root.path(), storage.path()));
        Self {
            root,
            _storage: storage,
            ctx,
            vault,
            seen,
            stop,
            server: Some(server),
            _launcher: Box::new(launcher),
            tasks: Mutex::new(Vec::new()),
            echo_key,
        }
    }
    fn curl(&self) -> String {
        format!("curl --http1.1 --silent --show-error --fail --connect-timeout 1 --max-time 2 -H 'Authorization: Bearer {{{{ck-secret:test}}}}' https://localhost:{}/api", self.vault.port)
    }
    fn lifetime(&self, bound: bool) -> subc_protocol::scope::ScopeStamp {
        if !bound {
            return stamp("worker");
        }
        serde_json::from_value(json!({"owner":{"kind":"reserved","module_id":"prefrontal"},"ref":"audit-run","kind":"ephemeral","scope_epoch":1,"owner_authorized":true,"parent":{"owner":{"kind":"reserved","module_id":"prefrontal"},"ref":"secret-bash","scope_epoch":1},"parent_state":"linked"})).unwrap()
    }
    fn launch(&self, command: &str, bound: bool, extra: serde_json::Value) -> Response {
        self.launch_with_vault(self.vault.clone(), command, bound, extra)
    }
    fn launch_with_vault(
        &self,
        vault: Arc<dyn SecretVault>,
        command: &str,
        bound: bool,
        extra: serde_json::Value,
    ) -> Response {
        let mut req = request(command);
        req.params["params"]
            .as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        let lifetime = self.lifetime(bound);
        let run = || {
            crate::bash_background::registry::with_scope_spawn(Some(lifetime.clone()), || {
                let launch = crate::commands::bash::handle(&req, &self.ctx);
                if extra["background"] == false {
                    crate::local_secret::finished_result_tests::foreground_reply(
                        &self.ctx, &req, launch,
                    )
                } else {
                    launch
                }
            })
        };
        with_vault(vault, || {
            if bound {
                crate::subc::with_secret_bound_identity_for_test(
                    self.root.path(),
                    stamp("head"),
                    lifetime.clone(),
                    run,
                )
            } else {
                crate::subc::with_secret_identity_for_test(self.root.path(), lifetime.clone(), run)
            }
        })
    }
    fn wait_file(&self, name: &str) {
        let until = Instant::now() + Duration::from_secs(15);
        while !self.root.path().join(name).exists() {
            assert!(
                Instant::now() < until,
                "missing {name}: {}",
                self.diagnostics()
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    }
    fn wait_requests(&self, count: usize) {
        wait(|| self.seen.lock().unwrap().len() >= count);
    }
    fn task(&self, response: &Response) -> String {
        assert!(response.success, "{response:?}");
        let id = response.data["task_id"].as_str().unwrap().to_owned();
        self.tasks.lock().unwrap().push(id.clone());
        id
    }
    fn diagnostics(&self) -> String {
        self.tasks
            .lock()
            .unwrap()
            .iter()
            .filter_map(|id| {
                self.ctx.bash_background().status(
                    id,
                    "secret-bash",
                    Some(self.root.path()),
                    Some(self._storage.path()),
                    8192,
                )
            })
            .map(|snapshot| {
                let output = |path: Option<String>| {
                    path.and_then(|path| std::fs::read_to_string(path).ok())
                        .unwrap_or_default()
                };
                format!(
                    "status={:?} exit={:?}\nstdout:{}\nstderr:{}",
                    snapshot.info.status,
                    snapshot.exit_code,
                    output(snapshot.output_path),
                    output(snapshot.stderr_path)
                )
            })
            .collect::<Vec<_>>()
            .join("\n")
    }
    fn wait_terminal(&self, id: &str) {
        wait(|| {
            self.ctx
                .bash_background()
                .status(
                    id,
                    "secret-bash",
                    Some(self.root.path()),
                    Some(self._storage.path()),
                    8192,
                )
                .is_some_and(|s| s.info.status.is_terminal())
        });
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        self.ctx.bash_background().shutdown();
        self.stop.store(true, Ordering::SeqCst);
        if let Some(server) = self.server.take() {
            server.join().unwrap();
        }
    }
}
fn wait(mut check: impl FnMut() -> bool) {
    let until = Instant::now() + Duration::from_secs(15);
    while !check() {
        assert!(Instant::now() < until, "condition did not become true");
        std::thread::sleep(Duration::from_millis(10));
    }
}
fn disconnected(address: SocketAddr) -> bool {
    TcpStream::connect(address).is_err()
}

#[test]
fn audit_authorizing_head_end_stops_run_proxy() {
    isolated("audit_authorizing_head_end_stops_run_proxy", || {
        let f = Fixture::new();
        let command = format!(
            "{}; : > first; {}; {}; : > second; sleep 30",
            f.curl(),
            crate::test_gate::gate("next", "sleep 0.05"),
            f.curl()
        );
        let id = f.task(&f.launch(&command, true, json!({})));
        f.wait_file("first");
        f.wait_requests(1);
        let address = f
            .ctx
            .bash_background()
            .secret_proxy_address_for_test(&id)
            .unwrap();
        assert!(
            f.ctx
                .bash_background()
                .live_scope_stamps()
                .iter()
                .any(|s| s == &stamp("head")),
            "head authorization missing from scope discovery"
        );
        f.ctx.bash_background().kill_scope(&stamp("head"));
        assert!(
            disconnected(address),
            "head ended while run listener stayed live"
        );
        std::fs::write(f.root.path().join("next"), b"go").unwrap();
        f.wait_file("second");
        assert_eq!(f.vault.materials.load(Ordering::SeqCst), 1);
    });
}

#[test]
fn audit_resolved_relaxed_secret_plan_refuses() {
    isolated("audit_resolved_relaxed_secret_plan_refuses", || {
        let f = Fixture::new();
        f.ctx.update_config(|c| {
            c.sandbox.profile.head = crate::config::SandboxMode::Standard;
            c.sandbox.profile.worker = crate::config::SandboxMode::Standard;
        });
        let reply = aft_engine::test_bridge::bash_remote::with_spawn_plan_for_test(
            SpawnPlan::Unenforced {
                mode: crate::config::SandboxMode::Standard,
                worker_gh_fence: false,
            },
            || f.launch("echo '{{ck-secret:test}}'", false, json!({})),
        );
        assert_eq!(code(&reply), Some("secrets_sandbox_required"));
        assert_eq!(reply.data["message"], "This command needs the strict sandbox because it uses a vault key, but the resolved plan has no strict native launcher. No command was started.");
        assert_eq!(f.vault.resolves.load(Ordering::SeqCst), 0);
    });
}

fn authorized(f: &Fixture) -> Launch {
    with_vault(f.vault.clone(), || {
        crate::subc::with_secret_identity_for_test(f.root.path(), stamp("worker"), || {
            authorize(
                "audit",
                &["test".into()],
                preflight(
                    &f.ctx,
                    "secret-bash",
                    false,
                    true,
                    crate::sandbox_spawn::SandboxRequirement::for_command("{{ck-secret:test}}")
                        .unwrap(),
                )
                .unwrap(),
                &HashMap::new(),
            )
            .unwrap_or_else(|r| panic!("{r:?}"))
        })
    })
}
#[test]
fn audit_a_workers_proxy_knows_the_ports_its_sandbox_forbids() {
    isolated(
        "audit_a_workers_proxy_knows_the_ports_its_sandbox_forbids",
        || {
            let f = Fixture::new();
            // A worker may write to the build folder, so AFT's own program must
            // not be this test's, which stands there.
            let program = f._storage.path().join("operator-aft");
            std::fs::write(&program, "operator executable fixture").unwrap();
            f.ctx
                .update_config(|config| config.gh_shim.binary_path = Some(program));
            let check = || {
                for worker in [false, true] {
                    let ports = crate::sandbox_spawn::with_worker_jail(worker, || {
                        let launch = authorized(&f);
                        let runtime = launch.runtime().lock().unwrap();
                        runtime.forbidden_loopback_ports()
                    });
                    assert_eq!(ports.contains(&4226), worker, "{ports:?}");
                }
            };
            with_safe_ptrace(|| with_isolated_account(2, check));
        },
    );
}

#[test]
fn audit_task_limit_cleans_unarmed_proxy_and_scratch() {
    isolated("audit_task_limit_cleans_unarmed_proxy_and_scratch", || {
        let f = Fixture::new();
        f.ctx.update_config(|c| c.max_background_bash_tasks = 0);
        let launch = authorized(&f);
        let retained = launch.runtime().clone();
        let address = retained.lock().unwrap().address();
        let scratch = launch.preflight().plan().temp_dir().unwrap().to_owned();
        let reply = crate::bash_background::spawn_with_secrets(
            "audit",
            "secret-bash",
            false,
            "echo '{{ck-secret:test}}'",
            crate::bash_background::BashShell::default(),
            "/bin/sh".into(),
            Some(f.root.path().to_owned()),
            None,
            crate::bash_background::HardKill::Default,
            &f.ctx,
            true,
            true,
            false,
            false,
            24,
            80,
            vec![],
            false,
            None,
            None,
            Some(launch),
        );
        assert!(!reply.success);
        assert!(
            disconnected(address),
            "unarmed proxy survived task-limit return"
        );
        assert!(!scratch.exists(), "task-limit return leaked scratch");
    });
}
#[test]
fn audit_arm_failure_cleans_transferred_scratch() {
    isolated("audit_arm_failure_cleans_transferred_scratch", || {
        let f = Fixture::new();
        let mut launch = authorized(&f);
        let retained = launch.runtime().clone();
        let address = retained.lock().unwrap().address();
        let scratch = launch.preflight().plan().temp_dir().unwrap().to_owned();
        let task = launch.preflight_mut().task_mut().take().unwrap();
        assert_ne!(unsafe { libc::getsid(0) }, std::process::id() as i32);
        assert!(retained.lock().unwrap().arm(std::process::id()).is_err());
        let _ = crate::bash_background::persistence::delete_resolved_task(&task);
        drop(launch);
        assert!(
            disconnected(address),
            "failed arm retained an unarmed proxy"
        );
        assert!(!scratch.exists(), "failed arm leaked transferred scratch");
    });
}

#[test]
fn audit_killing_revokes_before_term_grace() {
    isolated("audit_killing_revokes_before_term_grace", || {
        let f = Fixture::new();
        use crate::subc::scope_watch::{revision, Source};
        let before_arm = revision(Source::Shell);
        let command = format!(
            "trap ':' TERM; : > ready; {}; {}; : > term-request; while :; do sleep 0.05; done",
            crate::test_gate::gate("during-kill", "sleep 0.05"),
            f.curl()
        );
        let id = f.task(&f.launch(&command, false, json!({})));
        assert!(revision(Source::Shell) > before_arm);
        assert!(!f
            .ctx
            .bash_background()
            .secret_authorization_scope_stamps()
            .is_empty());
        f.wait_file("ready");
        let address = f
            .ctx
            .bash_background()
            .secret_proxy_address_for_test(&id)
            .unwrap();
        let (reached, release) =
            aft_engine::test_bridge::bash_remote::bash_background::registry::install_kill_signal_gate_for_test(&id);
        let registry = f.ctx.bash_background().clone();
        let before_stop = revision(Source::Shell);
        let killed_id = id.clone();
        let kill = std::thread::spawn(move || registry.kill(&killed_id, "secret-bash"));
        reached.recv_timeout(Duration::from_secs(10)).unwrap();
        assert!(revision(Source::Shell) > before_stop);
        assert!(f
            .ctx
            .bash_background()
            .secret_authorization_scope_stamps()
            .is_empty());
        assert_eq!(
            f.ctx
                .bash_background()
                .status(
                    &id,
                    "secret-bash",
                    Some(f.root.path()),
                    Some(f._storage.path()),
                    8192
                )
                .unwrap()
                .info
                .status,
            crate::protocol::BgTaskStatus::Killing
        );
        let closed_while_alive = disconnected(address);
        std::fs::write(f.root.path().join("during-kill"), b"go").unwrap();
        f.wait_file("term-request");
        release.send(()).unwrap();
        let _ = kill.join().unwrap();
        assert!(closed_while_alive, "Killing still admits proxy connections");
        assert_eq!(
            f.vault.materials.load(Ordering::SeqCst),
            0,
            "command obtained fresh material after Killing"
        );
    });
}

#[test]
fn audit_bundle_does_not_copy_private_pem() {
    isolated("audit_bundle_does_not_copy_private_pem", || {
        let f = Fixture::new();
        let key = rcgen::KeyPair::generate().unwrap();
        let cert = rcgen::CertificateParams::new(vec![])
            .unwrap()
            .self_signed(&key)
            .unwrap();
        let combined = f.root.path().join("combined.pem");
        std::fs::write(
            &combined,
            format!("{}{}\nNOT A CERTIFICATE\n", cert.pem(), key.serialize_pem()),
        )
        .unwrap();
        unsafe {
            std::env::set_var("SSL_CERT_FILE", &combined);
        }
        let out = f.root.path().join("bundle.pem");
        write_bundle(&out, &cert.pem()).unwrap();
        let bytes = std::fs::read_to_string(out).unwrap();
        assert!(!bytes.contains("PRIVATE KEY"));
        assert!(!bytes.contains("NOT A CERTIFICATE"));
        assert!(bytes.contains("BEGIN CERTIFICATE"));
    });
}

#[test]
fn audit_runtime_disables_core_dumps() {
    isolated("audit_runtime_disables_core_dumps", || {
        let f = Fixture::new();
        let _launch = authorized(&f);
        let mut limit: libc::rlimit = unsafe { std::mem::zeroed() };
        assert_eq!(unsafe { libc::getrlimit(libc::RLIMIT_CORE, &mut limit) }, 0);
        assert_eq!(limit.rlim_cur, 0);
        assert_eq!(limit.rlim_max, 0);
        #[cfg(target_os = "linux")]
        assert_eq!(unsafe { libc::prctl(libc::PR_GET_DUMPABLE) }, 0);
    });
}

#[test]
fn audit_runtime_built_unscanned_label_is_refused() {
    isolated("audit_runtime_built_unscanned_label_is_refused", || {
        let f = Fixture::new();
        let command = format!(": '{{{{ck-secret:test}}}}'; H='{{{{ck-secret:un''scanned}}}}'; curl --http1.1 --silent --fail --max-time 2 -H \"Authorization: Bearer $H\" https://localhost:{}/api; code=$?; printf '%s' \"$code\" > result", f.vault.port);
        let id = f.task(&f.launch(&command, false, json!({})));
        f.wait_terminal(&id);
        assert_eq!(
            std::fs::read_to_string(f.root.path().join("result")).unwrap(),
            "22"
        );
        assert_eq!(f.vault.resolves.load(Ordering::SeqCst), 0);
        assert_eq!(f.vault.materials.load(Ordering::SeqCst), 0);
        assert!(f.seen.lock().unwrap().is_empty());
    });
}

#[test]
fn audit_natural_completion_removes_proxy() {
    isolated("audit_natural_completion_removes_proxy", || {
        completion_cleanup(false)
    });
}

#[test]
fn audit_timeout_removes_proxy() {
    isolated("audit_timeout_removes_proxy", || completion_cleanup(true));
}

fn completion_cleanup(timeout: bool) {
    let f = Fixture::new();
    let command = format!(
        "printf '%s' \"${{SSL_CERT_FILE%/*}}\" > scratch-path; {}; : > first; {}",
        f.curl(),
        crate::test_gate::gate("finish", "sleep 0.05")
    );
    // Launch with no timeout: the timeout case induces it below, after the
    // curl has completed, so a slow runner cannot kill the command mid-curl
    // before `first` appears.
    let id = f.task(&f.launch(&command, false, json!({})));
    // The secret proxy is registered synchronously during spawn (see
    // `arm_secret_proxy` in `bash_background/registry/scope_control.rs`,
    // called from the piped launch path before the wrapper is released),
    // so its address is already present here. Capture it before waiting for
    // command progress: a read after `wait_file("first")` races proxy
    // removal once the task is terminal and fails with `None.unwrap()`.
    let address = f
        .ctx
        .bash_background()
        .secret_proxy_address_for_test(&id)
        .unwrap();
    f.wait_file("first");
    if timeout {
        // Induce the watchdog timeout now that the curl has finished: the
        // elapsed run time already exceeds this limit, so the next watchdog
        // pass records a timeout kill while the command waits in its gate.
        f.ctx
            .bash_background()
            .set_hard_kill_limit_ms_for_test(&id, "secret-bash", 1);
    } else {
        std::fs::write(f.root.path().join("finish"), b"go").unwrap();
    }
    f.wait_terminal(&id);
    wait(|| disconnected(address));
    wait(|| {
        f.ctx
            .bash_background()
            .secret_proxy_address_for_test(&id)
            .is_none()
    });
    let scratch = std::fs::read_to_string(f.root.path().join("scratch-path")).unwrap();
    // Completed commands retain ordinary scratch for later reads. Their secret
    // bundle and proxy ownership must still be released immediately.
    wait(|| !Path::new(&scratch).join("secret-trust.pem").exists());
    assert_eq!(f.vault.materials.load(Ordering::SeqCst), 1);
}

#[test]
fn audit_epoch_rebind_revokes_secret_not_ordinary_job() {
    isolated("audit_epoch_rebind_revokes_secret_not_ordinary_job", || {
        let f = Fixture::new();
        let id = f.task(&f.launch(
            &format!(
                "{}; : > first; {}; {}; : > second; sleep 30",
                f.curl(),
                crate::test_gate::gate("next", "sleep 0.05"),
                f.curl()
            ),
            true,
            json!({}),
        ));
        f.wait_file("first");
        f.wait_requests(1);
        let ordinary =
            crate::bash_background::registry::with_scope_spawn(Some(stamp("head")), || {
                crate::commands::bash::handle(&request("sleep 30"), &f.ctx)
            });
        let ordinary = f.task(&ordinary);
        let address = f
            .ctx
            .bash_background()
            .secret_proxy_address_for_test(&id)
            .unwrap();
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(crate::subc::confirm_secret_rebind_for_test(
                f.ctx.clone(),
                stamp("head"),
                &id,
            ));
        assert!(disconnected(address));
        std::fs::write(f.root.path().join("next"), b"go").unwrap();
        f.wait_file("second");
        assert_eq!(f.vault.materials.load(Ordering::SeqCst), 1);
        for task in [id, ordinary] {
            let snapshot = f
                .ctx
                .bash_background()
                .status(
                    &task,
                    "secret-bash",
                    Some(f.root.path()),
                    Some(f._storage.path()),
                    8192,
                )
                .unwrap();
            assert_eq!(
                snapshot.info.status,
                crate::protocol::BgTaskStatus::Running,
                "rebind killed a command"
            );
            assert!(crate::process_identity::is_process_alive(
                snapshot.child_pid.unwrap()
            ));
        }
    });
}

#[test]
fn audit_hardened_daemon_preserves_child_fd_aliases() {
    isolated("audit_hardened_daemon_preserves_child_fd_aliases", || {
        let f = Fixture::new();
        let _protection = authorized(&f);
        let id = f.task(&f.launch("printf data | cat /dev/stdin", false, json!({})));
        f.wait_terminal(&id);
        let snapshot = f
            .ctx
            .bash_background()
            .status(
                &id,
                "secret-bash",
                Some(f.root.path()),
                Some(f._storage.path()),
                8192,
            )
            .unwrap();
        assert_eq!(snapshot.exit_code, Some(0), "{}", f.diagnostics());
        assert_eq!(
            std::fs::read(snapshot.output_path.unwrap()).unwrap(),
            b"data"
        );
    });
}

#[test]
fn audit_live_vault_key_never_reaches_task_logs_previews_or_status() {
    isolated(
        "audit_live_vault_key_never_reaches_task_logs_previews_or_status",
        || {
            use crate::secret::transport::fake::{FakeClaustrum, Record, NONCE};
            use crate::secret::{
                ConsentOutcome, SecretConsentRequest, SecretConsentTransport, SubcSecretVault,
            };
            struct Phone {
                cards: std::sync::mpsc::Sender<SecretConsentRequest>,
                answer: Mutex<std::sync::mpsc::Receiver<ConsentOutcome>>,
            }
            impl SecretConsentTransport for Phone {
                fn file(&self, request: &SecretConsentRequest) -> ConsentOutcome {
                    self.hold(request, &Default::default())
                }
                fn hold(
                    &self,
                    request: &SecretConsentRequest,
                    cancel: &crate::secret::consent::Cancellation,
                ) -> ConsentOutcome {
                    if cancel.is_cancelled() {
                        return ConsentOutcome::Cancelled;
                    }
                    self.cards.send(request.clone()).unwrap();
                    self.answer
                        .lock()
                        .unwrap()
                        .recv_timeout(Duration::from_secs(30))
                        .unwrap_or(ConsentOutcome::Expired)
                }
                fn withhold(&self, _: &SecretConsentRequest) -> ConsentOutcome {
                    ConsentOutcome::Expired
                }
            }
            let (cards, received_card) = std::sync::mpsc::channel();
            let (answer, answered) = std::sync::mpsc::channel();
            crate::secret::consent::install_transport(Some(Arc::new(Phone {
                cards,
                answer: Mutex::new(answered),
            })));
            let f = Fixture::new();
            f.echo_key.store(true, Ordering::SeqCst);
            let daemon = FakeClaustrum::start();
            daemon.state.lock().unwrap().record = Some(Record {
                name: "test".into(),
                host: "localhost".into(),
                path: "/api".into(),
                location: "authorization_bearer".into(),
                key: KEY.to_vec(),
            });
            let transport = crate::secret::transport::SubcSecretUseTransport::for_test(
                daemon.path.clone(),
                subc_protocol::BindIdentity::new("live-secret-bash", "secret-bash"),
                Duration::from_secs(2),
                subc_client_rs::ConsumerIdentity {
                    module_id: "aft".into(),
                    launch_nonce: NONCE.into(),
                },
            );
            let vault = Arc::new(SubcSecretVault::new(Arc::new(transport)));
            let curl = f.curl().replace("--max-time 2", "--max-time 20");
            let command = format!("{curl}; printf '\\n'; {curl} >&2");
            let response = f.launch_with_vault(vault, &command, false, json!({}));
            let id = f.task(&response);
            let pending = received_card
                .recv_timeout(Duration::from_secs(30))
                .expect("the real request files its card");
            assert_eq!(
                pending.scope,
                crate::secret::SecretScope::from_stamp(&stamp("worker"))
            );
            assert!(
                f.seen.lock().unwrap().is_empty(),
                "approval holds the request before upstream dispatch"
            );
            let status_request: RawRequest = serde_json::from_value(json!({"id":"waiting-vault-status", "command":"bash_status", "session_id":"secret-bash", "params":{"task_id":id}})).unwrap();
            let waiting = crate::commands::bash_status::handle(&status_request, &f.ctx);
            let waiting_json = serde_json::to_string(&waiting).unwrap();
            assert!(waiting.success, "{waiting:?}");
            assert!(waiting_json.contains("secret test: waiting for your approval for localhost (requests wait up to 10 minutes)"));
            assert!(!waiting_json.contains(std::str::from_utf8(KEY).unwrap()));
            daemon
                .state
                .lock()
                .unwrap()
                .approve(&pending.statement_b64url);
            answer.send(ConsentOutcome::Answered).unwrap();
            f.wait_terminal(&id);
            let snapshot = f
                .ctx
                .bash_background()
                .status(
                    &id,
                    "secret-bash",
                    Some(f.root.path()),
                    Some(f._storage.path()),
                    8192,
                )
                .unwrap();
            assert_eq!(snapshot.exit_code, Some(0), "{}", f.diagnostics());
            let key = std::str::from_utf8(KEY).unwrap();
            let status_request: RawRequest = serde_json::from_value(json!({"id":"live-vault-status", "command":"bash_status", "session_id":"secret-bash", "params":{"task_id":id}})).unwrap();
            let status_reply = crate::commands::bash_status::handle(&status_request, &f.ctx);
            assert!(status_reply.success, "{status_reply:?}");
            for text in [
                serde_json::to_string(&response).unwrap(),
                snapshot.output_preview.clone(),
                serde_json::to_string(&snapshot).unwrap(),
                f.diagnostics(),
                serde_json::to_string(&status_reply).unwrap(),
            ] {
                assert!(
                    !text.contains(key),
                    "released material escaped into task observability"
                );
            }
            assert!(snapshot.output_preview.contains("{{ck-secret:test}}"));
            assert_eq!(f.seen.lock().unwrap().len(), 2);
            assert!(
                f.seen
                    .lock()
                    .unwrap()
                    .iter()
                    .all(|request| request.contains(key)),
                "the vault key actually reached the approved upstream"
            );
            assert_eq!(
                daemon.state.lock().unwrap().calls,
                3,
                "one approval ask and one release per real request"
            );
            assert_eq!(daemon.state.lock().unwrap().connections, 1);
        },
    );
}

#[test]
fn audit_unfilled_key_is_named_in_every_result_of_the_command() {
    isolated(
        "audit_unfilled_key_is_named_in_every_result_of_the_command",
        || {
            let f = Fixture::new();
            let port = f.vault.port;
            let reason = "the vault has no key with this name that you may use there.";
            let refused = format!("The saved key `test` wasn't filled in for localhost: {reason} The request wasn't sent. Ask the person to check the name and the sites the key is allowed for.");
            let sent = format!("The saved key `test` wasn't filled in for localhost: {reason} The request went out with the key's name as plain text.");
            let header = "Authorization: Bearer {{ck-secret:test}}";
            let curl = "curl --http1.1 --silent --show-error --max-time 10";
            let git = "GIT_TERMINAL_PROMPT=0 git";
            for (name, command, expected, reaches) in [
                (
                    "curl",
                    format!("{curl} -H '{header}' https://localhost:{port}/other"),
                    Some(&refused),
                    0,
                ),
                (
                    "git",
                    format!("{git} -c http.extraHeader='{header}' ls-remote https://localhost:{port}/other.git"),
                    Some(&refused),
                    0,
                ),
                (
                    "body",
                    format!("{curl} -H 'Content-Type: application/json' -d '{{\"key\":\"{{{{ck-secret:test}}}}\"}}' https://localhost:{port}/other"),
                    Some(&sent),
                    1,
                ),
                // The second try gets the key.
                (
                    "retry",
                    format!("{curl} -H '{header}' https://localhost:{port}/other; {}", f.curl()),
                    None,
                    1,
                ),
            ] {
                f.seen.lock().unwrap().clear();
                // While the command runs, bash_status names the key already.
                let gate = format!("finish-{name}");
                let ready = format!("ready-{name}");
                let command = format!(
                    "{command}; printf 'done\\n'; : > {ready}; {}",
                    crate::test_gate::gate(&gate, "sleep 0.05")
                );
                let id = f.task(&f.launch(&command, false, json!({})));
                f.wait_file(&ready);
                let status = || {
                    let request: RawRequest = serde_json::from_value(json!({"id":"unfilled-status", "command":"bash_status", "session_id":"secret-bash", "params":{"task_id":id}})).unwrap();
                    let reply = crate::commands::bash_status::handle(&request, &f.ctx);
                    assert!(reply.success, "{reply:?}");
                    reply.data["output_preview"].as_str().unwrap().to_owned()
                };
                let running = status();
                std::fs::write(f.root.path().join(&gate), b"go").unwrap();
                f.wait_terminal(&id);
                let ended = status();
                let registry = f.ctx.bash_background();
                let snapshot = registry
                    .status(&id, "secret-bash", Some(f.root.path()), Some(f._storage.path()), 8192)
                    .unwrap();
                let foreground =
                    crate::commands::bash_orchestrate::foreground_result_response("fg", snapshot)
                        .data["output"]
                        .as_str()
                        .unwrap()
                        .to_owned();
                let mut notice = String::new();
                wait(|| {
                    let found = registry
                        .drain_completions_for_session(Some("secret-bash"))
                        .into_iter()
                        .find(|completion| completion.task_id == id);
                    found.is_some_and(|completion| {
                        notice = completion.output_preview;
                        true
                    })
                });
                assert_eq!(f.seen.lock().unwrap().len(), reaches, "{name}");
                for (place, text) in [
                    ("running", &running),
                    ("ended", &ended),
                    ("foreground", &foreground),
                    ("notice", &notice),
                ] {
                    let lines: Vec<_> = text
                        .lines()
                        .filter(|line| line.starts_with("The saved key"))
                        .collect();
                    let expected: Vec<_> = expected.iter().map(|line| line.as_str()).collect();
                    assert_eq!(lines, expected, "{name} {place}: {text}\n{}", f.diagnostics());
                    // The notice shortens a command's output, so only the
                    // full results show the text the line comes after.
                    if matches!(place, "ended" | "foreground") && !expected.is_empty() {
                        assert!(
                            text.find("done").is_some_and(|done| done < text.find("The saved key").unwrap()),
                            "{name} {place}: {text}"
                        );
                    }
                }
            }
        },
    );
}

/// The command's time limit ends it while the person is still asked. Its
/// client gets no reply then, so only the result can name the reason.
#[test]
fn audit_time_limit_during_an_approval_names_the_open_card() {
    isolated(
        "audit_time_limit_during_an_approval_names_the_open_card",
        || {
            use crate::secret::consent::{Cancellation, Detached};
            use crate::secret::transport::fake::{FakeClaustrum, Record, NONCE};
            use crate::secret::{
                ConsentOutcome, SecretConsentRequest, SecretConsentTransport, SubcSecretVault,
            };
            use std::{future::Future, pin::Pin};

            struct Approvals {
                runtime: tokio::runtime::Handle,
                detached: Arc<std::sync::atomic::AtomicUsize>,
                asked: AtomicBool,
                expire: AtomicBool,
            }
            impl SecretConsentTransport for Approvals {
                fn runtime(&self) -> Option<tokio::runtime::Handle> {
                    Some(self.runtime.clone())
                }
                fn wait(
                    self: Arc<Self>,
                    _: SecretConsentRequest,
                    cancel: Cancellation,
                ) -> Pin<Box<dyn Future<Output = ConsentOutcome> + Send>> {
                    self.asked.store(true, Ordering::SeqCst);
                    // All commands with this key share one card and one wait,
                    // so the expiry has to end a wait that already runs.
                    Box::pin(async move {
                        while !self.expire.load(Ordering::SeqCst) {
                            let pause = Duration::from_millis(20);
                            if tokio::time::timeout(pause, cancel.cancelled())
                                .await
                                .is_ok()
                            {
                                return ConsentOutcome::Cancelled;
                            }
                        }
                        ConsentOutcome::Expired
                    })
                }
                fn detach(
                    self: Arc<Self>,
                    _: SecretConsentRequest,
                ) -> Pin<Box<dyn Future<Output = Detached> + Send>> {
                    self.detached.fetch_add(1, Ordering::SeqCst);
                    Box::pin(async { Detached::Confirmed })
                }
                fn file(&self, _: &SecretConsentRequest) -> ConsentOutcome {
                    unreachable!("the proxy waits")
                }
                fn withhold(&self, _: &SecretConsentRequest) -> ConsentOutcome {
                    ConsentOutcome::Cancelled
                }
            }
            let runtime = tokio::runtime::Builder::new_multi_thread()
                .worker_threads(1)
                .enable_all()
                .build()
                .unwrap();
            let detached = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let approvals = Arc::new(Approvals {
                runtime: runtime.handle().clone(),
                detached: detached.clone(),
                asked: AtomicBool::new(false),
                expire: AtomicBool::new(false),
            });
            crate::secret::consent::install_transport(Some(approvals.clone()));
            let f = Fixture::new();
            let daemon = FakeClaustrum::start();
            daemon.state.lock().unwrap().record = Some(Record {
                name: "test".into(),
                host: "localhost".into(),
                path: "/api".into(),
                location: "authorization_bearer".into(),
                key: KEY.to_vec(),
            });
            let transport = crate::secret::transport::SubcSecretUseTransport::for_test(
                daemon.path.clone(),
                subc_protocol::BindIdentity::new("late-secret-bash", "secret-bash"),
                Duration::from_secs(2),
                subc_client_rs::ConsumerIdentity {
                    module_id: "aft".into(),
                    launch_nonce: NONCE.into(),
                },
            );
            let vault = Arc::new(SubcSecretVault::new(Arc::new(transport)));
            let command = f.curl().replace("--max-time 2", "--max-time 60");
            let id = f.task(&f.launch_with_vault(
                vault.clone(),
                &command,
                false,
                json!({"timeout": 60_000}),
            ));
            // The first request of a process can take seconds until it's
            // here, so the time limit starts to count with the open card.
            crate::local_secret::finished_result_tests::wait_for("card", || {
                approvals.asked.load(Ordering::SeqCst)
            });
            f.ctx
                .bash_background()
                .set_hard_kill_limit_ms_for_test(&id, "secret-bash", 1);
            f.wait_terminal(&id);
            let snapshot = f
                .ctx
                .bash_background()
                .status(
                    &id,
                    "secret-bash",
                    Some(f.root.path()),
                    Some(f._storage.path()),
                    8192,
                )
                .unwrap();
            assert_eq!(
                snapshot.info.status,
                crate::protocol::BgTaskStatus::TimedOut
            );
            assert_eq!(snapshot.exit_code, Some(124));
            let note = "It was still waiting for the person's answer to the card.";
            // The replies add the sentence to the output. The state only says so.
            assert!(snapshot.timeout_waiting_on_local_approval, "{snapshot:?}");
            let lines: Vec<_> = snapshot
                .output_preview
                .lines()
                .filter(|line| line.starts_with("The saved key"))
                .collect();
            assert_eq!(
                lines,
                ["The saved key `test` wasn't filled in for localhost: the person hasn't answered the card yet. The request wasn't sent. You get a notice when they answer. If they allow it, run the command again."],
                "{}",
                snapshot.output_preview
            );

            let foreground = f.launch_with_vault(
                vault.clone(),
                &command,
                false,
                json!({"background":false, "wait":true, "timeout":6000}),
            );
            assert!(foreground.success, "{foreground:?}");
            assert_eq!(foreground.data["status"], "timed_out", "{foreground:?}");
            assert_eq!(foreground.data["exit_code"], 124);
            assert_eq!(
                foreground.data["output"]
                    .as_str()
                    .unwrap()
                    .matches(note)
                    .count(),
                1
            );
            assert_eq!(detached.load(Ordering::SeqCst), 2);

            approvals.expire.store(true, Ordering::SeqCst);
            let expired = f.launch_with_vault(
                vault,
                &command,
                false,
                json!({"background":false, "wait":true, "timeout":30_000}),
            );
            assert!(expired.success, "{expired:?}");
            assert_eq!(expired.data["status"], "failed", "{expired:?}");
            assert!(expired.data["output"].as_str().unwrap().contains(
                "The saved key `test` wasn't filled in for localhost: nobody answered the card in time. The request wasn't sent."
            ), "{expired:?}");
            assert!(f.seen.lock().unwrap().is_empty());
        },
    );
}
