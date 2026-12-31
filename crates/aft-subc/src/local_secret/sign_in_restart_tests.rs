//! The servers and the running shell belong to the controller, not to the AFT
//! registry process that launches and later replays the task.

use super::{key, spawn_test_context, spawn_test_request, Cards, Server as SshServer, Upstream};
use aft_engine::bash_background::secrets::{test_sources, with_ssh_test_setup, SshTestSetup};
use aft_engine::config::SandboxMode;
use aft_engine::local_secret::approval::{ApprovalFuture, Consent, Credential, CredentialHelper};
use aft_net::secret::vault::Material;
use aft_net::secret_proxy::tests::{Server as HttpsServer, TestUpstream, K1};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::fs;
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

// Match the admitted route installed by with_secret_identity_for_test.
const SESSION: &str = "secret-bash";
const OWNER_TEST: &str =
    "local_secret::known_servers_tests::sign_in_restart::restart_owner_fixture";
const ROOT: &str = "AFT_TEST_SIGN_IN_RESTART_ROOT";
const PHASE: &str = "AFT_TEST_SIGN_IN_RESTART_PHASE";
const REF: &str = "0123456789abcdef0123456789abcdef01234567";
const BEFORE: usize = 2;
const AFTER: usize = 5;

#[derive(Clone, Copy)]
enum Restart {
    Exit,
    Kill,
    Open,
    Card,
}

#[derive(Serialize, Deserialize)]
struct Setup {
    open: bool,
    open_card: bool,
    command: String,
    ssh_agent: Option<PathBuf>,
    https: Option<std::net::SocketAddr>,
    #[cfg(target_os = "macos")]
    other_git: Option<macos_git::OtherGit>,
}

#[cfg(target_os = "macos")]
#[path = "sign_in_restart_macos_git.rs"]
mod macos_git;

#[test]
fn local_sign_in_restart_git_orderly() {
    git(Restart::Exit);
}

#[test]
fn local_sign_in_restart_git_killed() {
    git(Restart::Kill);
}

#[test]
fn local_sign_in_restart_git_open_reports_loss() {
    git(Restart::Open);
}

#[test]
fn local_sign_in_restart_git_releases_again_after_a_card_was_open() {
    git(Restart::Card);
}

#[test]
fn local_sign_in_restart_ssh_orderly() {
    ssh(Restart::Exit);
}

#[test]
fn local_sign_in_restart_ssh_killed() {
    ssh(Restart::Kill);
}

#[test]
fn local_sign_in_restart_ssh_open_reports_loss() {
    ssh(Restart::Open);
}

fn git(restart: Restart) {
    git_case(
        restart,
        #[cfg(target_os = "macos")]
        None,
    );
}

fn git_case(restart: Restart, #[cfg(target_os = "macos")] other_git: Option<macos_git::OtherGit>) {
    let root = root();
    if !ready(root.path(), restart) {
        return;
    }
    #[cfg(target_os = "macos")]
    if let Some(other_git) = &other_git {
        other_git.prepare(root.path());
    }
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .worker_threads(2)
        .build()
        .unwrap();
    let logins = Arc::new(AtomicUsize::new(0));
    let server = runtime.block_on(HttpsServer::with_upstream(
        "git-restart",
        Some(git_upstream(logins.clone())),
    ));
    fs::write(root.path().join("upstream-ca.pem"), server.root_pem()).unwrap();
    let config = Setup {
        open: matches!(restart, Restart::Open),
        open_card: matches!(restart, Restart::Card),
        command: format!(
            "git -c protocol.version=0 ls-remote https://localhost:{}/org/repo.git | grep -q {REF}",
            server.address.port()
        ),
        ssh_agent: None,
        https: Some(server.address),
        #[cfg(target_os = "macos")]
        other_git,
    };
    run_matrix_case(root.path(), restart, config, || {
        logins.load(Ordering::Acquire)
    });
}

fn ssh(restart: Restart) {
    let root = root();
    if !ready(root.path(), restart) || !fixture_program(Path::new("/usr/sbin/sshd")) {
        return;
    }
    let login = key();
    let server = SshServer::start(root.path(), &login);
    let upstream = Upstream::new(login);
    let user = Command::new("id").arg("-un").output().unwrap().stdout;
    fs::write(
        root.path().join("home/.ssh/known_hosts"),
        format!("[127.0.0.1]:{} {}\n", server.port, server.host_key),
    )
    .unwrap();
    let open = matches!(restart, Restart::Open);
    // Without a wrapper, OpenSSH looks up the account's home rather than
    // $HOME. Point it at the fixture already recorded by the AFT agent.
    let trust = if open {
        " -o UserKnownHostsFile=\"$HOME/.ssh/known_hosts\""
    } else {
        ""
    };
    let config = Setup {
        open,
        open_card: false,
        command: format!(
            "ssh -v -o BatchMode=yes -o ConnectTimeout=4{trust} -p {} {}@127.0.0.1 true 2>ssh-last.log || grep -q '^Authenticated to .* using \"publickey\"' ssh-last.log",
            server.port,
            String::from_utf8(user).unwrap().trim()
        ),
        ssh_agent: Some(upstream.socket.clone()),
        https: None,
        #[cfg(target_os = "macos")]
        other_git: None,
    };
    run_matrix_case(root.path(), restart, config, || server.logins());
}

fn git_upstream(logins: Arc<AtomicUsize>) -> TestUpstream {
    use base64::Engine as _;
    use http_body_util::BodyExt as _;
    Arc::new(move |request| {
        let logins = logins.clone();
        Box::pin(async move {
            let body = |bytes| {
                http_body_util::Full::new(bytes::Bytes::from(bytes))
                    .map_err(|error| match error {})
                    .boxed_unsync()
            };
            let expected = format!(
                "Basic {}",
                base64::engine::general_purpose::STANDARD.encode([b"alice:", K1].concat())
            );
            assert_eq!(request.uri().path(), "/org/repo.git/info/refs");
            let response = hyper::Response::builder();
            if request
                .headers()
                .get("authorization")
                .is_some_and(|value| value == expected.as_str())
            {
                logins.fetch_add(1, Ordering::Release);
                let pkt = |s: &str| format!("{:04x}{s}", s.len() + 4);
                let advertisement = format!(
                    "{}0000{}0000",
                    pkt("# service=git-upload-pack\n"),
                    pkt(&format!("{REF} refs/heads/main\n"))
                );
                response
                    .header(
                        "content-type",
                        "application/x-git-upload-pack-advertisement",
                    )
                    .body(body(advertisement.into_bytes()))
                    .unwrap()
            } else {
                response
                    .status(401)
                    .header("www-authenticate", "Basic realm=restart-fixture")
                    .body(body(Vec::new()))
                    .unwrap()
            }
        })
    })
}

fn root() -> tempfile::TempDir {
    let workspace =
        Path::new(&std::env::var_os("CARGO_MANIFEST_DIR").unwrap()).join("../../target/scratch");
    fs::create_dir_all(&workspace).unwrap();
    // Fixture trust is given only to a folder that nobody else can open.
    let root = tempfile::Builder::new()
        .permissions(fs::Permissions::from_mode(0o700))
        .tempdir_in(workspace.canonicalize().unwrap())
        .unwrap();
    for folder in ["home/.ssh", "project", "storage"] {
        fs::create_dir_all(root.path().join(folder)).unwrap();
    }
    root
}

struct Owner {
    process: Child,
    log: PathBuf,
}

impl Owner {
    fn start(
        root: &Path,
        phase: &str,
        #[cfg(target_os = "macos")] other_git: Option<&macos_git::OtherGit>,
    ) -> Self {
        let log = root.join(format!("{phase}.log"));
        let output = fs::File::create(&log).unwrap();
        let mut owner = Command::new(std::env::current_exe().unwrap());
        #[cfg(target_os = "macos")]
        {
            // PATH is inherited from the fixture owner, not set by the command.
            const TOOLS: &str = "/Library/Developer/CommandLineTools/usr/bin";
            assert!(Path::new(TOOLS).join("git").is_file(), "no Git in {TOOLS}");
            owner
                .env("AFT_TEST_RAW_PATH", "1")
                .env("PATH", format!("{TOOLS}:/usr/bin:/bin:/usr/sbin:/sbin"))
                .env_remove("DEVELOPER_DIR");
            if let Some(other_git) = other_git {
                owner.envs(other_git.owner_env(root));
            }
        }
        let process = owner
            .args(["--exact", OWNER_TEST, "--nocapture"])
            .env(ROOT, root)
            .env(PHASE, phase)
            .env("HOME", root.join("home"))
            .env_remove("XDG_DATA_HOME")
            .env_remove("XDG_STATE_HOME")
            .env_remove("XDG_CONFIG_HOME")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .stdin(Stdio::null())
            .stdout(output.try_clone().unwrap())
            .stderr(output)
            .spawn()
            .unwrap();
        Self { process, log }
    }

    fn wait_for<T>(&mut self, detail: &str, check: impl FnMut() -> Option<T>) -> T {
        let mut check = check;
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            if let Some(value) = check() {
                return value;
            }
            let status = self.process.try_wait().unwrap();
            assert!(
                status.is_none() && Instant::now() < deadline,
                "{detail}: owner status={status:?}\n{}",
                fs::read_to_string(&self.log).unwrap()
            );
            std::thread::sleep(Duration::from_millis(25));
        }
    }

    fn finish(&mut self, killed: bool) {
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            if let Some(status) = self.process.try_wait().unwrap() {
                assert_eq!(
                    status.success(),
                    !killed,
                    "{status}\n{}",
                    fs::read_to_string(&self.log).unwrap()
                );
                return;
            }
            assert!(
                Instant::now() < deadline,
                "owner did not exit: {}",
                fs::read_to_string(&self.log).unwrap()
            );
            std::thread::sleep(Duration::from_millis(25));
        }
    }
}

impl Drop for Owner {
    fn drop(&mut self) {
        if self.process.try_wait().ok().flatten().is_none() {
            let _ = self.process.kill();
            let _ = self.process.wait();
        }
    }
}

fn run_matrix_case(root: &Path, restart: Restart, setup: Setup, logins: impl Fn() -> usize) {
    let expecting_continuity = !setup.open;
    fs::write(root.join("setup.json"), serde_json::to_vec(&setup).unwrap()).unwrap();
    let mut original = Owner::start(
        root,
        "launch",
        #[cfg(target_os = "macos")]
        setup.other_git.as_ref(),
    );
    original.wait_for("the first two real logins", || {
        (root.join("project/ready-to-restart").is_file() && logins() == BEFORE).then_some(())
    });
    #[cfg(target_os = "macos")]
    if let Some(other_git) = &setup.other_git {
        other_git.before_restart(root);
    }
    if setup.open_card {
        fs::write(root.join("project/arm-card"), b"go").unwrap();
        original.wait_for("an unanswered card on the old connection", || {
            root.join("card-open").is_file().then_some(())
        });
        assert_eq!(logins(), BEFORE);
    }
    if matches!(restart, Restart::Kill | Restart::Card) {
        original.process.kill().unwrap();
        original.finish(true);
    } else {
        fs::write(root.join("detach"), b"go").unwrap();
        original.finish(false);
    }
    fs::write(root.join("project/go"), b"go").unwrap();
    // At least the first post-restart request starts without an accepting AFT.
    std::thread::sleep(Duration::from_millis(250));
    let mut replacement = Owner::start(
        root,
        "adopt",
        #[cfg(target_os = "macos")]
        setup.other_git.as_ref(),
    );
    replacement.wait_for("the replacement to replay the same shell", || {
        fs::read_to_string(root.join("replayed"))
            .ok()
            .filter(|value| !value.is_empty())
    });
    replacement.finish(false);
    let replayed = fs::read_to_string(root.join("replayed")).unwrap();
    let attempts = fs::read_to_string(root.join("project/attempts")).unwrap();
    let attempts = attempts.lines().collect::<Vec<_>>();
    assert_eq!(
        attempts.len(),
        BEFORE + usize::from(setup.open_card) + AFTER
    );
    assert_eq!(attempts[..BEFORE], ["ok"; BEFORE]);
    if expecting_continuity {
        assert_eq!(
            replayed,
            "retained",
            "{attempts:?}; replacement output:\n{}",
            fs::read_to_string(&replacement.log).unwrap()
        );
        assert!(
            attempts[BEFORE..]
                .iter()
                .filter(|&&value| value == "ok")
                .count()
                >= AFTER - 1,
            "{attempts:?}"
        );
        assert!(logins() >= BEFORE + AFTER - 1);
        if setup.open_card {
            assert_eq!(attempts[BEFORE], "failed");
            let old = fs::read_to_string(root.join("card-open")).unwrap();
            let new = fs::read_to_string(root.join("card-adopt")).unwrap();
            assert!(old.starts_with("launch-") && new.starts_with("adopt-") && old != new);
        }
    } else {
        assert_eq!(replayed, "lost");
        assert_eq!(attempts[BEFORE..], ["failed"; AFTER]);
        assert_eq!(logins(), BEFORE);
    }
    #[cfg(target_os = "macos")]
    if let Some(other_git) = &setup.other_git {
        other_git.check(root);
    }
}

fn ready(root: &Path, restart: Restart) -> bool {
    if !fixture_program(&launcher()) {
        return false;
    }
    if matches!(restart, Restart::Open) {
        return true;
    }
    if !births_visible(root) {
        assert_ne!(
            std::env::var_os("AFT_TEST_REQUIRE_PEER_BIRTH").as_deref(),
            Some(std::ffi::OsStr::new("1")),
            "the confined sign-in fixture needs visible process births"
        );
        eprintln!("skipped: the confined sign-in fixture needs visible process births");
        return false;
    }
    #[cfg(target_os = "linux")]
    if !aft_engine::sandbox_spawn::sign_in_floor::probe_bubblewrap() {
        assert_ne!(
            std::env::var_os("AFT_TEST_REQUIRE_PEER_BIRTH").as_deref(),
            Some(std::ffi::OsStr::new("1")),
            "the confined sign-in fixture needs bubblewrap"
        );
        eprintln!("skipped: the confined sign-in fixture needs bubblewrap");
        return false;
    }
    true
}

fn launcher() -> PathBuf {
    std::env::var_os("AFT_TEST_AFT_BINARY")
        .map(PathBuf::from)
        .unwrap_or_else(|| cortexkit_test_support::cargo_profile_dir().join("aft"))
}

fn fixture_program(path: &Path) -> bool {
    if path.is_file() {
        return true;
    }
    assert_ne!(
        std::env::var_os("AFT_TEST_REQUIRE_PEER_BIRTH").as_deref(),
        Some(std::ffi::OsStr::new("1")),
        "the sign-in fixture needs {}",
        path.display()
    );
    eprintln!("skipped: the sign-in fixture needs {}", path.display());
    false
}

fn births_visible(root: &Path) -> bool {
    let mut probe = Owner::start(
        root,
        "probe",
        #[cfg(target_os = "macos")]
        None,
    );
    probe.wait_for("the hardened process probe", || {
        root.join("probe-ready").is_file().then_some(())
    });
    let visible =
        aft_engine::local_secret::output_reader::peer_birth_for_test(probe.process.id()).is_some();
    fs::write(root.join("probe-done"), b"go").unwrap();
    probe.finish(false);
    visible
}

fn wait_for_file(path: &Path) {
    let deadline = Instant::now() + Duration::from_secs(45);
    while !path.is_file() {
        assert!(Instant::now() < deadline, "waiting for {}", path.display());
        std::thread::sleep(Duration::from_millis(25));
    }
}

#[test]
fn restart_owner_fixture() {
    let Some(root) = std::env::var_os(ROOT).map(PathBuf::from) else {
        return;
    };
    let phase = std::env::var(PHASE).unwrap();
    if phase == "probe" {
        #[cfg(target_os = "linux")]
        assert_eq!(unsafe { libc::prctl(libc::PR_SET_DUMPABLE, 0, 0, 0, 0) }, 0);
        fs::write(root.join("probe-ready"), b"yes").unwrap();
        wait_for_file(&root.join("probe-done"));
        return;
    }
    let setup: Setup = serde_json::from_slice(&fs::read(root.join("setup.json")).unwrap()).unwrap();
    let project = root.join("project");
    let storage = root.join("storage");
    let launcher = launcher();
    assert!(
        launcher.is_file(),
        "build the native aft at {}",
        launcher.display()
    );
    let _launcher =
        crate::sandbox_spawn::install_sandbox_launcher_for_test(&project, launcher.clone());
    aft_base::platform_tls::install_default_provider();
    crate::local_secret::approval::install_shell_provider();
    let ctx = spawn_test_context(&project, &storage);
    let db = ctx.app().open_db(&storage.join("aft.db")).unwrap();
    ctx.bash_background().set_db_pool(db);
    aft_engine::sandbox_spawn::sign_in_floor::publish_user_roles(Some(!setup.open));
    ctx.update_config(|config| {
        crate::local_secret::setting::enable_for_test(config);
        config.git.co_author = "off".into();
        config.sandbox.profile.head = if setup.open {
            SandboxMode::Off
        } else {
            SandboxMode::Strict
        };
        #[cfg(target_os = "macos")]
        if let Some(other_git) = &setup.other_git {
            config.sandbox.profile.head = SandboxMode::Standard;
            other_git.configure_provider(&root, config);
        }
        if let Some(agent) = &setup.ssh_agent {
            config
                .bash
                .env
                .insert("SSH_AUTH_SOCK".into(), agent.to_str().unwrap().into());
        }
    });
    let stamp: subc_protocol::scope::ScopeStamp = serde_json::from_value(json!({
        "owner":{"kind":"reserved","module_id":aft_base::prefrontal::MODULE_ID},
        "ref":project.to_str().unwrap(),"scope_epoch":1,"kind":"head","owner_authorized":true
    }))
    .unwrap();
    let (_lost, lost) = tokio::sync::watch::channel(false);
    let consent = Arc::new(RestartCards {
        phase: phase.clone(),
        cards: Cards::default(),
        card_root: setup.open_card.then(|| root.clone()),
        #[cfg(target_os = "macos")]
        replace_caller: setup
            .other_git
            .as_ref()
            .and_then(|git| git.replacement_paths(&root)),
    });
    let vault = Arc::new(crate::local_secret::statement::fake::StrictVault::default());
    let helper = Some(Arc::new(GitHelper) as Arc<dyn CredentialHelper>);
    #[cfg(target_os = "macos")]
    let helper = if setup.other_git.is_some() {
        None
    } else {
        helper
    };
    let sources = test_sources::TestSources {
        consent: consent.clone(),
        vault: vault.clone(),
        helper,
        lost: lost.clone(),
        https: setup.https.map(|address| test_https(&root, address)),
    };
    let ssh_setup = SshTestSetup {
        consent,
        vault,
        lost,
        home: root.join("home"),
        known_hosts_plan: None,
        client: None,
    };
    let run = || {
        with_ssh_test_setup(ssh_setup, || {
            if phase == "launch" {
                let command = loop_command(&setup.command, setup.open_card);
                let mut request = spawn_test_request(SESSION, &command, true);
                request.session_id = Some(SESSION.into());
                request.params["params"]["timeout"] = json!(60_000);
                aft_engine::local_secret::output_reader::use_program_for_test(launcher.clone());
                let response =
                    crate::subc::with_secret_identity_for_test(&project, stamp.clone(), || {
                        crate::bash_background::registry::with_scope_spawn(Some(stamp), || {
                            aft_tools::commands::bash::handle(&request, &ctx)
                        })
                    });
                assert!(response.success, "{response:?}");
                let task = response.data["task_id"].as_str().unwrap();
                if !setup.open {
                    assert!(
                        storage.join("sign-in").join(task).join("owner").is_file(),
                        "eligible command did not leave a hand-over owner record: {response:?}"
                    );
                }
                fs::write(root.join("task"), task).unwrap();
                let deadline = Instant::now() + Duration::from_secs(25);
                while !root.join("detach").is_file() {
                    if Instant::now() >= deadline {
                        let snapshot = ctx.bash_background().status(
                            task,
                            SESSION,
                            Some(&project),
                            Some(&storage),
                            8192,
                        );
                        let stderr = snapshot
                            .as_ref()
                            .and_then(|task| task.stderr_path.as_ref())
                            .and_then(|path| fs::read_to_string(path).ok());
                        panic!("the original owner timed out; {snapshot:?}; stderr: {stderr:?}");
                    }
                    std::thread::sleep(Duration::from_millis(25));
                }
                ctx.bash_background().detach();
            } else {
                assert_eq!(phase, "adopt");
                let task = fs::read_to_string(root.join("task")).unwrap();
                let registry = ctx.bash_background();
                registry
                    .replay_session_for_project(&storage, SESSION, &project)
                    .unwrap();
                let snapshot = || {
                    registry
                        .status(&task, SESSION, Some(&project), Some(&storage), 8192)
                        .unwrap_or_else(|| {
                            panic!("the restarted registry did not adopt {task} in {SESSION}")
                        })
                };
                let initial = snapshot();
                assert!(!initial.info.status.is_terminal(), "{initial:?}");
                assert!(initial.secret_restart_notice_at.is_none());
                wait_for_file(&project.join("attempts-finished"));
                fs::write(project.join("finish"), b"go").unwrap();
                let deadline = Instant::now() + Duration::from_secs(8);
                loop {
                    let finished = snapshot();
                    if finished.info.status.is_terminal() {
                        assert!(matches!(finished.exit_code, Some(0 | 1)), "{finished:?}");
                        let outcome = if finished.secret_restart_notice_at.is_some() {
                            "lost"
                        } else {
                            "retained"
                        };
                        fs::write(root.join("replayed"), outcome).unwrap();
                        break;
                    }
                    assert!(Instant::now() < deadline, "{finished:?}");
                    std::thread::sleep(Duration::from_millis(25));
                }
                registry.detach();
            }
        })
    };
    let run = || test_sources::with_sources(sources, run);
    #[cfg(target_os = "macos")]
    if matches!(setup.other_git, Some(macos_git::OtherGit::FakeHomebrew)) {
        return test_sources::with_git_caller_fixture(&root, run);
    }
    run();
}

fn test_https(root: &Path, address: std::net::SocketAddr) -> test_sources::TestHttps {
    use rustls::pki_types::pem::PemObject as _;
    let certificate =
        rustls::pki_types::CertificateDer::from_pem_file(root.join("upstream-ca.pem")).unwrap();
    let mut store = rustls::RootCertStore::empty();
    store.add(certificate).unwrap();
    test_sources::TestHttps {
        host: "localhost".into(),
        address,
        tls: rustls::ClientConfig::builder()
            .with_root_certificates(store)
            .with_no_client_auth(),
    }
}

struct GitHelper;
impl CredentialHelper for GitHelper {
    fn configured(&self) -> bool {
        true
    }
    fn fill<'a>(
        &'a self,
        _: &'a crate::local_secret::statement::ProxyTarget,
        _: &'a str,
    ) -> ApprovalFuture<'a, Option<Credential>> {
        Box::pin(async {
            Ok(Some(Credential {
                username: zeroize::Zeroizing::new(b"alice".to_vec()),
                password: Material::new(K1.to_vec()),
            }))
        })
    }
}

struct RestartCards {
    phase: String,
    cards: Cards,
    card_root: Option<PathBuf>,
    #[cfg(target_os = "macos")]
    replace_caller: Option<(PathBuf, PathBuf)>,
}

impl Consent for RestartCards {
    fn request<'a>(
        &'a self,
        params: serde_json::Value,
        sealed: Option<&'a crate::local_secret::sealed_text::SealedText>,
    ) -> ApprovalFuture<'a, String> {
        Box::pin(async move {
            let id = self.cards.request(params, sealed).await?;
            Ok(format!("{}-{id}", self.phase))
        })
    }

    fn read<'a>(&'a self, id: &'a str, wait: bool) -> ApprovalFuture<'a, serde_json::Value> {
        Box::pin(async move {
            let original = id
                .strip_prefix(&self.phase)
                .and_then(|id| id.strip_prefix('-'))
                .unwrap();
            #[cfg(target_os = "macos")]
            if self.phase == "launch" {
                if let Some((replacement, caller)) = &self.replace_caller {
                    if replacement.exists() {
                        fs::rename(replacement, caller).unwrap();
                    }
                }
            }
            if let Some(root) = &self.card_root {
                if self.phase == "launch" && root.join("project/arm-card").is_file() {
                    fs::write(root.join("card-open"), id).unwrap();
                    return std::future::pending().await;
                }
                if self.phase == "adopt" {
                    fs::write(root.join("card-adopt"), id).unwrap();
                }
            }
            let mut answer = self.cards.read(original, wait).await?;
            answer["elicitation_id"] = json!(id);
            Ok(answer)
        })
    }

    fn withdraw<'a>(
        &'a self,
        card: &'a crate::local_secret::cards::PendingCard,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = crate::local_secret::cards::Withdrawal> + Send + 'a>,
    > {
        self.cards.withdraw(card)
    }
}

fn loop_command(client: &str, open_card: bool) -> String {
    let extra_attempt = if open_card {
        "wait_for_gate arm-card; attempt"
    } else {
        ""
    };
    format!(
        r#"
        attempt() {{
            if {client}; then
                echo ok >>attempts
            else
                echo failed >>attempts
                failed=1
            fi
            sleep .2
        }}
        wait_for_gate() {{
            deadline=$((SECONDS + 45))
            while ! test -f "$1"; do
                test "$SECONDS" -lt "$deadline" || exit 77
                sleep .025
            done
        }}
        for n in 1 2; do attempt; done
        : >ready-to-restart
        {extra_attempt}
        wait_for_gate go
        failed=0
        for n in 1 2 3 4 5; do attempt; done
        : >attempts-finished
        wait_for_gate finish
        test "$failed" -eq 0
    "#
    )
}
