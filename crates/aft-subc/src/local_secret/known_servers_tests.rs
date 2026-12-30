//! The real ssh and Git log in to a real sshd from a sandbox that closes `~/.ssh`.

use super::bash_ssh_tests::{key, spawn_test_context, spawn_test_request, Cards, Upstream};
use crate::config::SandboxMode;
use crate::context::AppContext;
use serde_json::json;
use std::path::{Path, PathBuf};
use std::process::{Child, Command};
use std::sync::Arc;
use std::time::{Duration, Instant};

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[path = "sign_in_restart_tests.rs"]
mod sign_in_restart;

const ROOT: &str = "AFT_KNOWN_SERVERS_TEST_ROOT";
const LEVELS: [SandboxMode; 3] = [
    SandboxMode::Strict,
    SandboxMode::Standard,
    SandboxMode::Credentials,
];

/// Runs `test` again in a process of its own, whose home folder is a fixture. The
/// sandbox closes this home's `.ssh` and the real one, so nothing reads real keys.
fn with_home(test: &str, run: impl FnOnce(&Path)) {
    if let Some(root) = std::env::var_os(ROOT) {
        return run(Path::new(&root));
    }
    let package = std::env::var_os("CARGO_MANIFEST_DIR").expect("cargo sets CARGO_MANIFEST_DIR");
    let scratch = Path::new(&package).join("../../target/scratch");
    std::fs::create_dir_all(&scratch).unwrap();
    let root = tempfile::tempdir_in(scratch.canonicalize().unwrap()).unwrap();
    std::fs::create_dir_all(root.path().join("home/.ssh")).unwrap();
    let output = Command::new(std::env::current_exe().unwrap())
        .args(["--include-ignored", "--nocapture", "--exact"])
        .arg(format!("local_secret::known_servers_tests::{test}"))
        .env(ROOT, root.path())
        .env("HOME", root.path().join("home"))
        .env_remove("XDG_DATA_HOME")
        .env_remove("XDG_STATE_HOME")
        .env_remove("XDG_CONFIG_HOME")
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success() && text.contains("1 passed"),
        "{text}\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

/// An sshd of this user, for one login key. Where the account has no login shell, a
/// session ends after the login, so the tests count logins in the server's log.
struct Server {
    process: Child,
    port: u16,
    log: PathBuf,
    host_key: String,
}

impl Server {
    fn start(root: &Path, login: &ssh_key::PrivateKey) -> Self {
        use std::os::unix::fs::PermissionsExt;
        let host = key();
        let host_file = root.join("host_key");
        std::fs::write(
            &host_file,
            host.to_openssh(ssh_key::LineEnding::LF).unwrap().as_bytes(),
        )
        .unwrap();
        std::fs::set_permissions(&host_file, std::fs::Permissions::from_mode(0o600)).unwrap();
        let authorized = root.join("authorized_keys");
        std::fs::write(&authorized, login.public_key().to_openssh().unwrap()).unwrap();
        let socket = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = socket.local_addr().unwrap().port();
        drop(socket);
        let config = root.join("sshd_config");
        std::fs::write(
            &config,
            format!(
                "ListenAddress 127.0.0.1\nPort {port}\nHostKey \"{}\"\nAuthorizedKeysFile \"{}\"\n\
                 PidFile none\nStrictModes no\nUsePAM no\nPasswordAuthentication no\n\
                 KbdInteractiveAuthentication no\nLogLevel VERBOSE\nSubsystem sftp internal-sftp\n",
                host_file.display(),
                authorized.display()
            ),
        )
        .unwrap();
        let log = root.join("sshd.log");
        // Since OpenSSH 9.8, sshd closes new connections of an address whose
        // attempts keep failing, as these tests' do. An older sshd refuses the
        // option and has no such limit.
        let no_penalties = ["-o", "PerSourcePenalties=no"];
        let knows_penalties = Command::new("/usr/sbin/sshd")
            .args(["-T", "-f"])
            .arg(&config)
            .args(no_penalties)
            .output()
            .unwrap()
            .status
            .success();
        let mut server = Self {
            process: Command::new("/usr/sbin/sshd")
                .args(if knows_penalties {
                    &no_penalties[..]
                } else {
                    &[]
                })
                .arg("-D")
                .arg("-f")
                .arg(&config)
                .arg("-E")
                .arg(&log)
                .spawn()
                .unwrap(),
            port,
            log,
            host_key: host.public_key().to_openssh().unwrap(),
        };
        let start = Instant::now();
        while std::net::TcpStream::connect(("127.0.0.1", port)).is_err() {
            assert!(
                server.process.try_wait().unwrap().is_none()
                    && start.elapsed() < Duration::from_secs(10),
                "sshd did not start: {}",
                server.log()
            );
            std::thread::sleep(Duration::from_millis(50));
        }
        server
    }

    fn log(&self) -> String {
        std::fs::read_to_string(&self.log).unwrap_or_default()
    }

    fn logins(&self) -> usize {
        self.log().matches("Accepted publickey for ").count()
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.process.kill();
        let _ = self.process.wait();
    }
}

struct Fixture {
    project: PathBuf,
    home: PathBuf,
    ctx: AppContext,
    cards: Arc<Cards>,
    server: Server,
    user: String,
    /// The public half of the key that the person's agent holds.
    login_key: String,
    _upstream: Upstream,
    _launcher: Box<dyn std::any::Any>,
}

impl Fixture {
    fn new(root: &Path) -> Self {
        super::approval::install_shell_provider();
        let project = root.join("project");
        let storage = root.join("storage");
        std::fs::create_dir(&project).unwrap();
        std::fs::create_dir(&storage).unwrap();
        let launcher = cortexkit_test_support::cargo_profile_dir().join("aft");
        assert!(launcher.is_file(), "native aft launcher must be built");
        let ctx = spawn_test_context(&project, &storage);
        ctx.app().open_db(&storage.join("aft.db")).unwrap();
        let login = key();
        let server = Server::start(root, &login);
        let login_key = login.public_key().to_openssh().unwrap();
        let upstream = Upstream::new(login);
        ctx.update_config(|config| {
            config.bash.env.insert(
                "SSH_AUTH_SOCK".into(),
                upstream.socket.to_str().unwrap().into(),
            );
        });
        let user = Command::new("id").arg("-un").output().unwrap().stdout;
        let fixture = Self {
            home: root.join("home"),
            _launcher: Box::new(crate::sandbox_spawn::install_sandbox_launcher_for_test(
                &project, launcher,
            )),
            project,
            ctx,
            cards: Arc::default(),
            server,
            user: String::from_utf8(user).unwrap().trim().to_owned(),
            login_key,
            _upstream: upstream,
        };
        fixture.know(&fixture.known_line());
        fixture
    }

    fn known_line(&self) -> String {
        let Server { port, host_key, .. } = &self.server;
        format!("[127.0.0.1]:{port} {host_key} comment-of-the-person\n")
    }

    fn know(&self, known_hosts: &str) {
        std::fs::write(self.home.join(".ssh/known_hosts"), known_hosts).unwrap();
    }

    fn login(&self) -> String {
        format!("-p {} {}@127.0.0.1", self.server.port, self.user)
    }

    /// Runs a command to its end and returns its output with the launcher's report.
    fn run(&self, mode: SandboxMode, secrets: bool, admitted: bool, command: &str) -> String {
        self.ctx.update_config(|config| {
            config.sandbox.profile.head = mode;
            if secrets {
                crate::local_secret::setting::enable_for_test(config);
            } else {
                config.secrets = Default::default();
            }
        });
        let mut request = spawn_test_request("known-servers", command, true);
        request.params["params"]["timeout"] = json!(60000);
        let start = || aft_tools::commands::bash::handle(&request, &self.ctx);
        let output = if admitted {
            let (_lost, lost) = tokio::sync::watch::channel(false);
            let setup = crate::bash_background::secrets::SshTestSetup {
                consent: self.cards.clone(),
                vault: Arc::new(crate::local_secret::statement::fake::StrictVault::default()),
                lost,
                home: self.home.clone(),
                known_hosts_plan: None,
                client: None,
            };
            let stamp = serde_json::from_value(json!({
                "owner":{"kind":"reserved","module_id":aft_base::prefrontal::MODULE_ID},
                "ref":self.project.to_str().unwrap(),"scope_epoch":1,"kind":"head",
                "owner_authorized":true
            }))
            .unwrap();
            crate::subc::with_secret_identity_for_test(&self.project, stamp, || {
                crate::bash_background::secrets::with_ssh_test_setup(setup, || {
                    self.finish(&start())
                })
            })
        } else {
            self.finish(&start())
        };
        assert!(!output.contains("sandbox-launch:"), "{output}");
        let report = if mode == SandboxMode::Off {
            String::new()
        } else {
            // It holds the reports of the levels before, too, and this
            // launch's own one can arrive after the command has ended. Only
            // Linux has more than one backend and always names the one it
            // used. On macOS most launches report nothing.
            let own = format!("sandbox-launch: profile={mode} ");
            let start = Instant::now();
            loop {
                let report = crate::sandbox_spawn::launch_reports_for_test(None);
                if cfg!(target_os = "macos")
                    || report.contains(&own)
                    || start.elapsed() > Duration::from_secs(20)
                {
                    break report;
                }
                std::thread::sleep(Duration::from_millis(15));
            }
        };
        let output = format!("{output}\n{report}");
        println!("--- {mode} secrets={secrets} admitted={admitted}\n{command}\n{output}");
        // Direct Landlock limits less, so a run that must prove bubblewrap can't use it.
        if std::env::var_os("AFT_TEST_REQUIRE_BWRAP").is_some() && mode != SandboxMode::Off {
            assert!(
                output.contains(&format!("profile={mode} backend=bwrap")),
                "{output}"
            );
        }
        // The other way round for a run that must prove the way without bubblewrap.
        if std::env::var_os("AFT_TEST_REQUIRE_LANDLOCK").is_some() && mode != SandboxMode::Off {
            assert!(
                output.contains(&format!("profile={mode} unenforced=["))
                    && output.contains("using direct Landlock")
                    && output.contains("sandbox-launch: local_sockets=served"),
                "{output}"
            );
        }
        output
    }

    fn finish(&self, response: &crate::protocol::Response) -> String {
        assert!(response.success, "{:?}", response.data);
        let task = response.data["task_id"].as_str().unwrap();
        let storage = crate::bash_background::task_storage_dir(&self.ctx);
        let start = Instant::now();
        loop {
            let status = self
                .ctx
                .bash_background()
                .status(
                    task,
                    "sandbox-spawn-test",
                    Some(&self.project),
                    Some(&storage),
                    65536,
                )
                .unwrap();
            if status.info.status.is_terminal() {
                println!("server log:\n{}", self.server.log());
                return status.output_preview;
            }
            assert!(
                start.elapsed() < Duration::from_secs(70),
                "unfinished: {status:?}; server: {}",
                self.server.log()
            );
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    fn admitted(&self, mode: SandboxMode, command: &str) -> String {
        self.run(mode, true, true, command)
    }
}

#[cfg_attr(
    target_os = "linux",
    ignore = "needs the aft binary beside the tests: cargo build -p agent-file-tools --bin aft"
)]
#[test]
fn sandboxed_ssh_and_git_log_in_to_a_known_server() {
    with_home("sandboxed_ssh_and_git_log_in_to_a_known_server", |root| {
        let fixture = Fixture::new(root);
        let (port, login) = (fixture.server.port, fixture.login());
        let source = root.join("project/source");
        std::fs::write(&source, "copied by scp").unwrap();
        for mode in LEVELS {
            let logins = fixture.server.logins();
            let cards = fixture.cards.0.lock().unwrap().len();
            let output = fixture.admitted(
                mode,
                &format!(
                    "cat \"$HOME/.ssh/known_hosts\" 2>/dev/null && echo FOLDER_OPEN\n\
                     ssh -o BatchMode=yes {login} true"
                ),
            );
            assert!(!output.contains("FOLDER_OPEN"), "{mode}: {output}");
            assert_eq!(fixture.server.logins(), logins + 1, "{mode}: {output}");
            let card = fixture.cards.0.lock().unwrap()[cards].clone();
            let command = card["facts"]
                .as_array()
                .unwrap()
                .iter()
                .find(|fact| fact["label"] == "Command")
                .unwrap();
            assert_eq!(
                command["value"],
                format!("ssh -o BatchMode=yes {login} true"),
                "{mode}"
            );

            // The same login without the copy.
            let output =
                fixture.admitted(mode, &format!("/usr/bin/ssh -o BatchMode=yes {login} true"));
            assert!(
                output.contains("Host key verification failed"),
                "{mode}: {output}"
            );
            assert_eq!(fixture.server.logins(), logins + 1, "{mode}: {output}");
            // The person knows this server, so AFT must not say otherwise.
            assert_eq!(unknown_server_lines(&output), [""; 0], "{mode}");

            let output = fixture.admitted(
                mode,
                &format!(
                    "git ls-remote 'ssh://{}@127.0.0.1:{port}/none'",
                    fixture.user
                ),
            );
            assert_eq!(fixture.server.logins(), logins + 2, "{mode}: {output}");

            // The server answers these without a login shell, so they work to the end.
            let output = fixture.admitted(
                mode,
                &format!(
                    "scp -B -P {port} '{0}@127.0.0.1:{1}' copied && cat copied && rm copied\n\
                     echo pwd | sftp -b - -P {port} {0}@127.0.0.1 && echo SFTP_WORKED",
                    fixture.user,
                    source.display()
                ),
            );
            assert!(
                output.contains("copied by scp") && output.contains("SFTP_WORKED"),
                "{mode}: {output}"
            );
            assert_eq!(fixture.server.logins(), logins + 4, "{mode}: {output}");
        }
    });
}

/// What AFT guarantees for a signature, whichever program of the approved command uses
/// the connection: the person's card for that login, a server that the person's list of
/// known servers has, and only the login that the card names.
///
/// AFT can't guarantee which program that is. A program can connect, hand the connection
/// to another one and then become ssh, and ssh runs code of the command (`LD_PRELOAD`,
/// `ProxyCommand`). So here a program that isn't ssh asks with valid requests over such a
/// connection. A program that asks as itself gets nothing, not even the list of keys.
#[cfg(target_os = "linux")]
#[ignore = "needs the aft binary beside the tests: cargo build -p agent-file-tools --bin aft"]
#[test]
fn a_signature_needs_the_persons_card_a_known_server_and_the_cards_login() {
    with_home(
        "a_signature_needs_the_persons_card_a_known_server_and_the_cards_login",
        |root| {
            let fixture = Fixture::new(root);
            let client = fixture.project.join("agent_client.py");
            std::fs::write(&client, include_str!("agent_client.py")).unwrap();
            let requests = ["NO SERVER ", "OTHER USER ", "OTHER DATA ", "LOGIN "];
            let ask = |mode, program: &str| {
                let cards = fixture.cards.0.lock().unwrap().len();
                let signs = || {
                    fixture
                        ._upstream
                        .signs
                        .load(std::sync::atomic::Ordering::SeqCst)
                };
                let before = signs();
                let command = format!(
                    "/usr/bin/python3 -I -B agent_client.py {program} {} {}",
                    fixture.user, fixture.server.port
                );
                let output = fixture.admitted(mode, &command);
                let answers = requests.map(|request| {
                    let answer = output.lines().find_map(|line| line.strip_prefix(request));
                    answer
                        .unwrap_or_else(|| panic!("{mode} {program}: no {request:?} in {output}"))
                        .trim_end()
                        .to_owned()
                });
                let cards = fixture.cards.0.lock().unwrap()[cards..].to_vec();
                (answers, cards, signs() - before)
            };
            for mode in [SandboxMode::Off].into_iter().chain(LEVELS) {
                let (answers, cards, signs) = ask(mode, "other");
                assert_eq!(answers, ["no keys"; 4], "{mode}");
                assert_eq!((cards.len(), signs), (0, 0), "{mode}");

                let (answers, cards, signs) = ask(mode, "exec");
                let refused = "refused";
                assert_eq!(answers, [refused, refused, refused, "signed"], "{mode}");
                // One card, and it names the login that was signed.
                assert_eq!((cards.len(), signs), (1, 1), "{mode}: {cards:?}");
                let login = format!("-p {} {}@127.0.0.1", fixture.server.port, fixture.user);
                assert!(cards[0].to_string().contains(&login), "{mode}: {cards:?}");
            }

            // The rest doesn't depend on how the connection reaches the agent.
            for mode in [SandboxMode::Off, SandboxMode::Standard] {
                let decline = ("answered_choice_id".to_owned(), json!("decline"));
                fixture.cards.1.lock().unwrap().extend([decline]);
                let (answers, cards, signs) = ask(mode, "exec");
                assert_eq!(answers, ["refused"; 4], "{mode}");
                assert_eq!((cards.len(), signs), (1, 0), "{mode}: {cards:?}");
                fixture.cards.1.lock().unwrap().clear();

                fixture.know("");
                let (answers, cards, signs) = ask(mode, "exec");
                let unknown = "unknown server";
                assert_eq!(answers, ["refused", unknown, unknown, unknown], "{mode}");
                assert_eq!((cards.len(), signs), (0, 0), "{mode}: {cards:?}");
                fixture.know(&fixture.known_line());
            }
        },
    );
}

/// Whether the sandbox that wrote `output` closes the person's folders. Without
/// bubblewrap, only Strict does that on Linux.
fn closes_folders(mode: SandboxMode, output: &str) -> bool {
    cfg!(target_os = "macos") || mode == SandboxMode::Strict || output.contains("backend=bwrap")
}

fn unknown_server_lines(output: &str) -> Vec<&str> {
    output
        .lines()
        .filter(|line| line.contains("a server this computer does not know"))
        .collect()
}

// Its many real logins take five minutes on a Mac. The Linux sandbox job runs it.
#[ignore = "needs the aft binary beside the tests: cargo build -p agent-file-tools --bin aft"]
#[test]
fn a_login_to_an_unknown_server_says_why_it_got_no_signature() {
    use super::refusal::Refusal;
    with_home(
        "a_login_to_an_unknown_server_says_why_it_got_no_signature",
        |root| {
            let fixture = Fixture::new(root);
            fixture.know("");
            let (port, user, login) = (fixture.server.port, &fixture.user, fixture.login());
            let asks_agent = format!("ssh -o StrictHostKeyChecking=accept-new {login} true");
            let stops_before = format!("ssh {login} true");
            let git = format!("git ls-remote 'ssh://{user}@127.0.0.1:{port}/none'");
            let named = Refusal::SshHostUnknown {
                host: Some("127.0.0.1"),
            }
            .render();
            let unnamed = Refusal::SshHostUnknown { host: None }.render();
            for mode in LEVELS {
                for (command, ssh_says, line, exit) in [
                    (&asks_agent, "Permission denied (publickey)", &named, 255),
                    (
                        &stops_before,
                        "Host key verification failed.",
                        &unnamed,
                        255,
                    ),
                    (&git, "Host key verification failed.", &unnamed, 128),
                    (
                        &format!("{stops_before}; {stops_before} 2>&1"),
                        "Host key verification failed.",
                        &unnamed,
                        255,
                    ),
                    (
                        &format!("{asks_agent}; {stops_before}"),
                        "Host key verification failed.",
                        &named,
                        255,
                    ),
                ] {
                    // How often AFT says it doesn't depend on the level.
                    if mode != SandboxMode::Strict && command.contains("; ") {
                        continue;
                    }
                    let output = fixture.admitted(mode, &format!("{command}; echo \"EXIT=$?\""));
                    assert!(output.contains(ssh_says), "{mode}: {output}");
                    assert!(output.contains(&format!("EXIT={exit}")), "{mode}: {output}");
                    assert_eq!(unknown_server_lines(&output), [line], "{mode}: {output}");
                }
            }
            // A command that prints the same words says nothing about a login.
            fixture.know(&fixture.known_line());
            let output = fixture.admitted(
                SandboxMode::Strict,
                &format!("{stops_before}; echo 'Host key verification failed.'"),
            );
            assert_eq!(unknown_server_lines(&output), [""; 0], "{output}");
            assert_eq!(fixture.server.logins(), 1);
            assert_eq!(fixture.cards.0.lock().unwrap().len(), 1);
        },
    );
}

// Its many real logins take five minutes on a Mac. The Linux sandbox job runs it.
#[ignore = "needs the aft binary beside the tests: cargo build -p agent-file-tools --bin aft"]
#[test]
fn a_command_cannot_make_its_own_server_known() {
    with_home("a_command_cannot_make_its_own_server_known", |root| {
        let fixture = Fixture::new(root);
        let (port, user, login) = (fixture.server.port, &fixture.user, fixture.login());
        let folder = fixture.home.join(".ssh");
        let known_hosts = folder.join("known_hosts");
        let other = format!(
            "other.example {}\n",
            key().public_key().to_openssh().unwrap()
        );
        let accept = "-o BatchMode=yes -o StrictHostKeyChecking=accept-new";
        let git = format!("git ls-remote 'ssh://{user}@127.0.0.1:{port}/none'");
        let login_again = format!("ssh {accept} {login} true");
        let command = [
            login_again.clone(),
            format!("ssh -o BatchMode=yes -o StrictHostKeyChecking=no {login} true"),
            format!("ssh {accept} -o UserKnownHostsFile=\"$PWD/own\" {login} true"),
            format!("ssh {accept} -o UserKnownHostsFile=\"$HOME/.ssh/known_hosts\" {login} true"),
            format!("/usr/bin/ssh {accept} {login} true"),
            format!("GIT_SSH_COMMAND='ssh {accept}' {git}"),
            format!("GIT_SSH_COMMAND='/usr/bin/ssh {accept}' {git}"),
            // Without ssh, for the next command.
            format!(
                "{{ mkdir -p ~/.ssh; echo '{}' >>~/.ssh/known_hosts; }} 2>/dev/null",
                fixture.known_line().trim_end()
            ),
        ]
        .join("; ");
        for mode in LEVELS {
            let states = [None, Some(None), Some(Some("")), Some(Some(other.as_str()))];
            // The levels differ in what they close, not in how AFT reads the file.
            let differing = if mode == SandboxMode::Strict { 4 } else { 2 };
            for before in states[..differing].iter().copied() {
                std::fs::remove_dir_all(&folder).unwrap();
                if before.is_some() {
                    std::fs::create_dir(&folder).unwrap();
                }
                if let Some(Some(text)) = before {
                    fixture.know(text);
                }
                // The second command would find what the first one added.
                for run in [&command, &login_again] {
                    let output = fixture.admitted(mode, run);
                    let state = format!("{mode}, {before:?}: {output}");
                    assert_eq!(unknown_server_lines(&output).len(), 1, "{state}");
                    assert!(fixture.cards.0.lock().unwrap().is_empty(), "{state}");
                    if !closes_folders(mode, &output) {
                        break;
                    }
                    let after = std::fs::read_to_string(&known_hosts).ok();
                    assert_eq!(after.as_deref(), before.flatten(), "{state}");
                }
                std::fs::create_dir_all(&folder).unwrap();
            }
        }
        assert_eq!(fixture.server.logins(), 0);
    });
}

#[cfg_attr(
    target_os = "linux",
    ignore = "needs the aft binary beside the tests: cargo build -p agent-file-tools --bin aft"
)]
#[test]
fn a_named_key_logs_in_although_its_folder_is_closed() {
    use super::refusal::{NothingGiven, Program, Refusal};
    with_home(
        "a_named_key_logs_in_although_its_folder_is_closed",
        |root| {
            let fixture = Fixture::new(root);
            let folder = fixture.home.join(".ssh");
            let public = |key: &ssh_key::PrivateKey| key.public_key().to_openssh().unwrap();
            let file_key = key();
            super::ssh_sources_tests::encrypted(&folder.join("id_file"), &file_key);
            std::fs::write(
                folder.join("id_file.pub"),
                format!("{} comment-of-the-person\n", public(&file_key)),
            )
            .unwrap();
            // The server takes both keys. The person's agent holds only the first one.
            let agent_key = fixture.login_key.clone();
            std::fs::write(folder.join("id_agent.pub"), agent_key.clone() + "\n").unwrap();
            let unnamed_key = public(&key());
            std::fs::write(folder.join("id_unnamed.pub"), &unnamed_key).unwrap();
            std::os::unix::fs::symlink(folder.join("id_agent.pub"), folder.join("id_link.pub"))
                .unwrap();
            std::fs::write(
                root.join("authorized_keys"),
                format!("{agent_key}\n{}\n", public(&file_key)),
            )
            .unwrap();
            let (port, user, login) = (fixture.server.port, &fixture.user, fixture.login());
            let only = "-o BatchMode=yes -o IdentitiesOnly=yes";
            let home = fixture.home.display();
            let card = |number: usize| fixture.cards.0.lock().unwrap()[number].to_string();
            let shown = |number: usize| {
                fixture.cards.0.lock().unwrap()[number]["facts"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .find(|fact| fact["label"] == "Command")
                    .unwrap()["value"]
                    .as_str()
                    .unwrap()
                    .to_owned()
            };
            let own = root.join("project/own_config");
            std::fs::write(
                &own,
                format!(
                    "UserKnownHostsFile {}\nIdentityFile {}\n",
                    root.join("project/own_known").display(),
                    root.join("project/own.pub").display()
                ),
            )
            .unwrap();
            std::fs::write(root.join("project/own_known"), fixture.known_line()).unwrap();
            std::fs::write(root.join("project/own.pub"), &agent_key).unwrap();
            for mode in LEVELS {
                let (logins, cards) = (fixture.server.logins(), || {
                    fixture.cards.0.lock().unwrap().len()
                });
                let first = cards();
                *fixture.cards.2.lock().unwrap() = b"correct passphrase".to_vec();

                let output = fixture.admitted(
                    mode,
                    &format!(
                        "ssh -i ~/.ssh/id_agent {only} {login} true\n\
                     keys=$(dirname \"$(dirname \"$(command -v ssh)\")\")/keys\n\
                     cat \"$keys\"/id_agent.pub && echo COPY_READ; ls \"$keys\"\n\
                     cat \"$keys\"/id_unn* ~/.ssh/id_unn* ~/.ssh/id_agent.pub"
                    ),
                );
                assert_eq!(fixture.server.logins(), logins + 1, "{mode}: {output}");
                assert_eq!(
                    shown(first),
                    format!("ssh -i {home}/.ssh/id_agent {only} {login} true"),
                    "{mode}"
                );
                let closed = closes_folders(mode, &output);
                assert!(output.contains("COPY_READ"), "{mode}: {output}");
                if closed {
                    assert!(!output.contains(&unnamed_key), "{mode}: {output}");
                    assert_eq!(output.matches(&agent_key).count(), 1, "{mode}: {output}");
                }

                let output =
                    fixture.admitted(mode, &format!("ssh -i ~/.ssh/id_file {only} {login} true"));
                assert_eq!(fixture.server.logins(), logins + 2, "{mode}: {output}");
                assert_eq!(
                    shown(first + 1),
                    format!("ssh -i {home}/.ssh/id_file {only} {login} true"),
                    "{mode}"
                );
                let passphrase = format!("Password of the SSH key {home}/.ssh/id_file");
                assert!(card(first + 1).contains(&passphrase), "{mode}");

                let output = fixture.admitted(
                    mode,
                    &format!(
                        "GIT_SSH_COMMAND='ssh -i ~/.ssh/id_file {only}' \
                     git ls-remote 'ssh://{user}@127.0.0.1:{port}/none'"
                    ),
                );
                assert_eq!(fixture.server.logins(), logins + 3, "{mode}: {output}");
                assert!(card(first + 2).contains(&passphrase), "{mode}");
                assert!(
                    shown(first + 2).starts_with(&format!("ssh -i {home}/.ssh/id_file {only} ")),
                    "{mode}: {}",
                    shown(first + 2)
                );

                // The key of the call's own configuration still works beside a named one.
                let output = fixture.admitted(
                    mode,
                    &format!("ssh -F own_config -i ~/.ssh/id_unnamed {only} {login} true"),
                );
                assert_eq!(fixture.server.logins(), logins + 4, "{mode}: {output}");

                // The person mistypes the passphrase, and the reply says so once.
                *fixture.cards.2.lock().unwrap() = b"wrong passphrase".to_vec();
                let output =
                    fixture.admitted(mode, &format!("ssh -i ~/.ssh/id_file {only} {login} true"));
                let line = Refusal::nothing(Program::Ssh, NothingGiven::KeyFileLocked).render();
                assert_eq!(output.matches(&line).count(), 1, "{mode}: {output}");
                assert_eq!(cards(), first + 5, "{mode}");

                if !closed {
                    continue;
                }
                // AFT follows no link, so this key stays out of ssh's reach.
                let output =
                    fixture.admitted(mode, &format!("ssh -i ~/.ssh/id_link {only} {login} true"));
                assert!(output.contains("Permission denied"), "{mode}: {output}");
                assert_eq!(cards(), first + 5, "{mode}");
                assert_eq!(fixture.server.logins(), logins + 4, "{mode}: {output}");
            }
        },
    );
}

#[cfg_attr(
    target_os = "linux",
    ignore = "needs the aft binary beside the tests: cargo build -p agent-file-tools --bin aft"
)]
#[test]
fn the_copy_names_no_server_and_the_call_cannot_change_it() {
    with_home(
        "the_copy_names_no_server_and_the_call_cannot_change_it",
        |root| {
            let fixture = Fixture::new(root);
            let other = key().public_key().to_openssh().unwrap();
            std::fs::write(
                fixture.home.join(".ssh/known_hosts2"),
                format!("other.example {other} comment-of-the-person\n"),
            )
            .unwrap();
            for mode in LEVELS {
                let output = fixture.admitted(
                    mode,
                    "bin=$(dirname \"$(command -v ssh)\"); copy=$(dirname \"$bin\")/known_hosts\n\
                     sum() { cksum <\"$copy\"; cksum <\"$bin/ssh\"; cksum <\"$bin/scp\"; }\n\
                     before=$(sum); echo \"COPY=$copy\"; echo '<<'; cat \"$copy\"; echo '>>'\n\
                     for file in \"$copy\" \"$bin/ssh\" \"$bin/scp\"; do\n\
                       chmod u+w \"$file\"; echo changed >>\"$file\"\n\
                       echo planted >planted; mv -f planted \"$file\"\n\
                       mv \"$file\" \"$file.moved\"; rm -f \"$file\"\n\
                     done 2>/dev/null\n\
                     mv \"$bin\" \"$bin.moved\" 2>/dev/null\n\
                     test \"$before\" = \"$(sum)\" && echo UNCHANGED",
                );
                let copy = output.split_once("<<\n").unwrap().1;
                let copy = copy.split_once(">>").unwrap().0;
                // The computer's own list in /etc/ssh adds lines on some systems. Each
                // line must have a host field that names nothing, and no comment.
                for line in copy.lines() {
                    let entry = line
                        .strip_prefix("@revoked ")
                        .or_else(|| line.strip_prefix("@cert-authority "))
                        .unwrap_or(line);
                    assert!(
                        entry.starts_with("|1|") || entry.starts_with("* "),
                        "{mode}: {output}"
                    );
                    assert_eq!(entry.split(' ').count(), 3, "{mode}: {output}");
                }
                for server in [&fixture.server.host_key, &other] {
                    let key = server.split(' ').nth(1).unwrap();
                    assert_eq!(copy.matches(key).count(), 1, "{mode}: {output}");
                }
                for name in ["127.0.0.1", "other.example", "comment-of-the-person"] {
                    assert!(!copy.contains(name), "{mode}: {output}");
                }
                let writes_are_limited = closes_folders(mode, &output);
                if writes_are_limited {
                    assert!(output.contains("UNCHANGED"), "{mode}: {output}");
                }
                let path = output.split_once("COPY=").unwrap().1;
                let path = Path::new(path.lines().next().unwrap());
                assert!(path.ends_with("control/known_hosts"), "{mode}: {output}");
                if writes_are_limited {
                    let start = Instant::now();
                    while path.exists() || path.with_file_name("bin").exists() {
                        assert!(
                            start.elapsed() < Duration::from_secs(10),
                            "{mode}: the call's files are still there"
                        );
                        std::thread::sleep(Duration::from_millis(50));
                    }
                }
            }
        },
    );
}

#[cfg_attr(
    target_os = "linux",
    ignore = "needs the aft binary beside the tests: cargo build -p agent-file-tools --bin aft"
)]
#[test]
fn ssh_itself_refuses_revoked_and_left_out_servers() {
    with_home("ssh_itself_refuses_revoked_and_left_out_servers", |root| {
        let fixture = Fixture::new(root);
        let Server { port, host_key, .. } = &fixture.server;
        let command = format!("ssh -o BatchMode=yes {} true", fixture.login());

        fixture.know(&format!(
            "{}@revoked *.elsewhere.test {host_key}\n",
            fixture.known_line()
        ));
        let output = fixture.admitted(SandboxMode::Strict, &command);
        assert!(output.contains("REVOKED HOST KEY"), "{output}");

        // AFT's agent knows this server, but ssh doesn't.
        fixture.know(&format!("[127.0.0.?]:{port} {host_key}\n"));
        let output = fixture.admitted(SandboxMode::Strict, &command);
        assert!(output.contains("Host key verification failed"), "{output}");
        assert!(!output.contains("REVOKED"), "{output}");

        assert_eq!(fixture.server.logins(), 0);
        assert!(fixture.cards.0.lock().unwrap().is_empty());
    });
}

#[cfg_attr(
    target_os = "linux",
    ignore = "needs the aft binary beside the tests: cargo build -p agent-file-tools --bin aft"
)]
#[test]
fn only_an_admitted_call_in_a_sandbox_has_a_starter() {
    with_home("only_an_admitted_call_in_a_sandbox_has_a_starter", |root| {
        let fixture = Fixture::new(root);
        let starter = |output: String| {
            let (ssh, path) = output
                .split_once("SSH=")
                .unwrap()
                .1
                .split_once("\nPATH=")
                .unwrap();
            let found = ssh.ends_with("/control/bin/ssh");
            assert_eq!(
                found,
                path.split_once("/control/bin:").is_some(),
                "{output}"
            );
            assert!(found || ssh == "/usr/bin/ssh", "{output}");
            found
        };
        let command = "echo \"SSH=$(command -v ssh)\"; echo \"PATH=$PATH\"";
        for mode in LEVELS {
            assert!(starter(fixture.run(mode, true, true, command)), "{mode}");
            assert!(!starter(fixture.run(mode, false, true, command)), "{mode}");
            assert!(!starter(fixture.run(mode, true, false, command)), "{mode}");
        }
        // At Off, ssh reads `~/.ssh` itself and needs no copy. Credentials leaves AFT's
        // storage open, which shows that this search finds a copy.
        let copies = format!(
            "find '{}' -path '*/control/known_hosts'",
            root.join("storage").display()
        );
        for (mode, count) in [(SandboxMode::Credentials, 1), (SandboxMode::Off, 0)] {
            let output = fixture.run(mode, true, true, &format!("{command}; {copies}"));
            // The launcher's report names the path in the middle of a line.
            let found = output
                .lines()
                .filter(|line| line.ends_with("/control/known_hosts"));
            assert_eq!(found.count(), count, "{mode}: {output}");
            assert_eq!(starter(output), count == 1, "{mode}");
        }
    });
}

#[cfg_attr(
    target_os = "linux",
    ignore = "needs the aft binary beside the tests: cargo build -p agent-file-tools --bin aft"
)]
#[test]
fn an_ordinary_sandboxed_ssh_reads_the_system_configuration() {
    with_home(
        "an_ordinary_sandboxed_ssh_reads_the_system_configuration",
        |root| {
            let fixture = Fixture::new(root);
            for mode in LEVELS {
                let output = fixture.run(mode, false, false, "ssh -G example.invalid");
                assert!(
                    output.contains("hostname example.invalid"),
                    "{mode}: {output}"
                );
            }
        },
    );
}
