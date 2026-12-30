use crate::{context::AppContext, local_secret::cards, protocol::RawRequest};
use aft_engine::local_secret::{approval, helper, ssh_agent::Login};
use aft_tools::commands::bash::handle;
use serde_json::json;
use std::io::{Read, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::{
    atomic::{AtomicUsize, Ordering},
    Arc, Mutex,
};
use std::time::Duration;

fn put_string(out: &mut Vec<u8>, value: &[u8]) {
    out.extend_from_slice(&(value.len() as u32).to_be_bytes());
    out.extend_from_slice(value);
}

struct Reader<'a>(&'a [u8]);
impl<'a> Reader<'a> {
    fn new(bytes: &'a [u8]) -> Self {
        Self(bytes)
    }
    fn bytes(&mut self, count: usize) -> Option<&'a [u8]> {
        let bytes = self.0.get(..count)?;
        self.0 = &self.0[count..];
        Some(bytes)
    }
    fn byte(&mut self) -> Option<u8> {
        Some(self.bytes(1)?[0])
    }
    fn u32(&mut self) -> Option<u32> {
        Some(u32::from_be_bytes(self.bytes(4)?.try_into().ok()?))
    }
    fn string(&mut self) -> Option<&'a [u8]> {
        let count = self.u32()? as usize;
        self.bytes(count)
    }
    fn done(&self) -> bool {
        self.0.is_empty()
    }
}

fn verify_signature(public: &[u8], data: &[u8], signature: &[u8]) {
    let mut public = Reader::new(public);
    assert_eq!(public.string(), Some(b"ssh-ed25519".as_slice()));
    let key = ring::signature::UnparsedPublicKey::new(
        &ring::signature::ED25519,
        public.string().unwrap(),
    );
    assert!(public.done());
    let mut signature = Reader::new(signature);
    assert_eq!(signature.string(), Some(b"ssh-ed25519".as_slice()));
    let bytes = signature.string().unwrap();
    assert!(signature.done());
    key.verify(data, bytes).unwrap();
}

pub(super) fn key() -> ssh_key::PrivateKey {
    ssh_key::PrivateKey::random(&mut rand::rngs::OsRng, ssh_key::Algorithm::Ed25519).unwrap()
}

fn signature(key: &ssh_key::PrivateKey, data: &[u8]) -> Vec<u8> {
    use ssh_signature::Signer;
    let signature: ssh_key::Signature = key.try_sign(data).unwrap();
    signature.try_into().unwrap()
}

fn receive(socket: &mut UnixStream) -> std::io::Result<Vec<u8>> {
    let mut length = [0; 4];
    socket.read_exact(&mut length)?;
    let size = u32::from_be_bytes(length) as usize;
    assert!(size <= 1_048_576);
    let mut bytes = vec![0; size];
    socket.read_exact(&mut bytes)?;
    Ok(bytes)
}

fn exchange(socket: &mut UnixStream, bytes: &[u8]) -> std::io::Result<Vec<u8>> {
    let mut framed = Vec::new();
    put_string(&mut framed, bytes);
    socket.write_all(&framed)?;
    receive(socket)
}

pub(crate) struct Upstream {
    pub(super) socket: PathBuf,
    pub(crate) signs: Arc<AtomicUsize>,
    stop: Arc<std::sync::atomic::AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
    _root: tempfile::TempDir,
}

impl Upstream {
    pub(super) fn new(private: ssh_key::PrivateKey) -> Self {
        let root = tempfile::tempdir_in(helper::socket_parent()).unwrap();
        let socket = root.path().join("upstream.sock");
        let server = UnixListener::bind(&socket).unwrap();
        server.set_nonblocking(true).unwrap();
        let signs = Arc::new(AtomicUsize::new(0));
        let count = signs.clone();
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let stopped = stop.clone();
        let thread = std::thread::spawn(move || {
            while !stopped.load(Ordering::Acquire) {
                match server.accept() {
                    Ok((mut socket, _)) => {
                        // On macOS an accepted socket inherits the listener's
                        // non-blocking mode, and then a read that comes before
                        // the request fails instead of waiting.
                        socket.set_nonblocking(false).unwrap();
                        socket
                            .set_read_timeout(Some(Duration::from_secs(5)))
                            .unwrap();
                        let request = receive(&mut socket).unwrap();
                        let public = private.public_key().to_bytes().unwrap();
                        let mut response = Vec::new();
                        match request[0] {
                            11 => {
                                response.push(12);
                                response.extend_from_slice(&1u32.to_be_bytes());
                                put_string(&mut response, &public);
                                put_string(&mut response, b"fake upstream");
                            }
                            13 => {
                                let mut reader = Reader::new(&request[1..]);
                                assert_eq!(reader.string(), Some(public.as_slice()));
                                let data = reader.string().unwrap();
                                let signed = signature(&private, data);
                                assert_eq!(reader.u32(), Some(0));
                                assert!(reader.done());
                                count.fetch_add(1, Ordering::SeqCst);
                                response.push(14);
                                put_string(&mut response, &signed);
                            }
                            other => panic!("unexpected upstream operation {other}"),
                        }
                        let mut framed = Vec::new();
                        put_string(&mut framed, &response);
                        socket.write_all(&framed).unwrap();
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(5))
                    }
                    Err(error) => panic!("upstream accept: {error}"),
                }
            }
        });
        Self {
            socket,
            signs,
            stop,
            thread: Some(thread),
            _root: root,
        }
    }
}

impl Drop for Upstream {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        self.thread.take().unwrap().join().unwrap();
    }
}

#[derive(Default)]
pub(super) struct Cards(
    pub(super) Mutex<Vec<serde_json::Value>>,
    /// Members that replace those of the approving answer.
    pub(super) Mutex<serde_json::Map<String, serde_json::Value>>,
    /// What the person types into a card that asks for a passphrase.
    pub(super) Mutex<Vec<u8>>,
);

impl approval::Consent for Cards {
    fn request<'a>(
        &'a self,
        params: serde_json::Value,
        _: Option<&'a crate::local_secret::sealed_text::SealedText>,
    ) -> approval::ApprovalFuture<'a, String> {
        Box::pin(async move {
            super::approval::validate_filed_card(&params).unwrap();
            let mut requests = self.0.lock().unwrap();
            requests.push(params);
            Ok(format!("ssh-wire-{}", requests.len()))
        })
    }
    fn read<'a>(&'a self, id: &'a str, _: bool) -> approval::ApprovalFuture<'a, serde_json::Value> {
        Box::pin(async move {
            let mut record = json!({"kind":"consent","state":"answered","elicitation_id":id,"round":0,"answered_choice_id":"once"});
            let number = id
                .strip_prefix("ssh-wire-")
                .unwrap()
                .parse::<usize>()
                .unwrap();
            let input = self.0.lock().unwrap()[number - 1]["inputs"][0].clone();
            if input.is_object() {
                let typed = self.2.lock().unwrap();
                record["answered_choice_id"] = json!("send");
                record["answer_inputs"] =
                    super::ssh_sources_tests::sealed_passphrase(&input, id, &typed);
            }
            record
                .as_object_mut()
                .unwrap()
                .extend(self.1.lock().unwrap().clone());
            Ok(record)
        })
    }
    fn withdraw<'a>(
        &'a self,
        _: &'a cards::PendingCard,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = cards::Withdrawal> + Send + 'a>> {
        Box::pin(async { cards::Withdrawal::Replied })
    }
}

#[test]
fn local_ssh_client() {
    let Some(path) = std::env::var_os("AFT_SSH_WIRING_RESULT") else {
        return;
    };
    let path = PathBuf::from(path);
    let socket = std::env::var_os("SSH_AUTH_SOCK").expect("managed socket missing");
    std::fs::write(path.with_extension("socket"), socket.as_encoded_bytes()).unwrap();
    if let Some(other) = std::env::var_os("AFT_SSH_WIRING_OTHER") {
        let mut outsider = UnixStream::connect(other).unwrap();
        outsider
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        assert!(
            exchange(&mut outsider, &[11]).is_err(),
            "another call's socket accepted this caller"
        );
    }
    let adds_server = std::env::var_os("AFT_SSH_WIRING_ADD");
    if let Some(known_hosts) = &adds_server {
        std::fs::copy(path.with_extension("line"), known_hosts).unwrap();
    }
    let mut socket = UnixStream::connect(&socket).unwrap_or_else(|error| {
        let folder = Path::new(&socket).parent().map(std::fs::read_dir);
        panic!("{error}: {socket:?}, its folder: {folder:?}")
    });
    socket
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    let listed = exchange(&mut socket, &[11]).unwrap();
    let mut reader = Reader::new(&listed);
    assert_eq!(reader.byte(), Some(12));
    assert_eq!(reader.u32(), Some(1));
    let public = reader.string().unwrap().to_vec();
    assert_eq!(reader.string(), Some(b"fake upstream".as_slice()));
    assert!(reader.done());
    let host =
        ssh_key::PrivateKey::from_openssh(std::fs::read(path.with_extension("host")).unwrap())
            .unwrap();
    let mut bind = vec![27];
    put_string(&mut bind, b"session-bind@openssh.com");
    put_string(&mut bind, &host.public_key().to_bytes().unwrap());
    put_string(&mut bind, b"bound session");
    put_string(&mut bind, &signature(&host, b"bound session"));
    bind.push(0);
    let finish = |outcome: &[u8]| {
        std::fs::write(&path, outcome).unwrap();
        while !path.with_extension("release").exists() {
            std::thread::sleep(Duration::from_millis(10));
        }
    };
    let bound = exchange(&mut socket, &bind);
    if adds_server.is_some() {
        // AFT closes the connection after it refuses a server.
        finish(if bound.is_err() {
            b"refused"
        } else {
            b"accepted"
        });
        return;
    }
    assert_eq!(bound.unwrap(), [6]);
    let mut data = Vec::new();
    put_string(&mut data, b"bound session");
    data.push(50);
    put_string(&mut data, b"alice");
    put_string(&mut data, b"ssh-connection");
    put_string(&mut data, b"publickey");
    data.push(1);
    put_string(&mut data, b"ssh-ed25519");
    put_string(&mut data, &public);
    let mut sign = vec![13];
    put_string(&mut sign, &public);
    put_string(&mut sign, &data);
    sign.extend_from_slice(&0u32.to_be_bytes());
    let signed = exchange(&mut socket, &sign);
    if path.with_extension("exit-on-refusal").exists() {
        assert!(signed.as_ref().is_err() || matches!(signed.as_deref(), Ok([5])));
        eprintln!("Permission denied (publickey).");
        std::process::exit(255);
    }
    let signed = signed.unwrap();
    let mut reader = Reader::new(&signed);
    assert_eq!(reader.byte(), Some(14));
    verify_signature(&public, &data, reader.string().unwrap());
    assert!(reader.done());
    finish(b"verified");
}

fn wait_for_file(path: &Path, ctx: &AppContext, task: &str, root: &Path) {
    let start = std::time::Instant::now();
    while !path.exists() {
        if start.elapsed() >= Duration::from_secs(20) {
            let storage = crate::bash_background::task_storage_dir(ctx);
            let status = ctx
                .bash_background()
                .status(
                    task,
                    "sandbox-spawn-test",
                    Some(root),
                    Some(&storage),
                    16384,
                )
                .unwrap();
            panic!("no fixture result at {}: {status:?}", path.display());
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

pub(crate) fn await_terminal(ctx: &AppContext, root: &Path, task: &str) {
    let storage = crate::bash_background::task_storage_dir(ctx);
    let start = std::time::Instant::now();
    loop {
        let status = ctx
            .bash_background()
            .status(task, "sandbox-spawn-test", Some(root), Some(&storage), 4096)
            .unwrap();
        if status.info.status.is_terminal() {
            return;
        }
        assert!(
            start.elapsed() < Duration::from_secs(10),
            "task failed to finish: {status:?}"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// The agent whose calls these tests run.
pub(crate) fn stamp(root: &Path) -> subc_protocol::scope::ScopeStamp {
    serde_json::from_value(json!({
        "owner":{"kind":"reserved","module_id":aft_base::prefrontal::MODULE_ID},
        "ref":root.to_str().unwrap(),"scope_epoch":1,"kind":"head","owner_authorized":true
    }))
    .unwrap()
}

/// Real bash calls whose test client plays ssh and logs in to one synthetic host.
pub(crate) struct Wiring {
    pub(crate) root: tempfile::TempDir,
    pub(super) storage: tempfile::TempDir,
    home: PathBuf,
    host: ssh_key::PrivateKey,
    pub(crate) upstream: Upstream,
    pub(crate) ctx: AppContext,
    pub(super) cards: Arc<Cards>,
}

impl Wiring {
    pub(crate) fn new() -> Self {
        super::approval::install_shell_provider();
        let root = tempfile::tempdir().unwrap();
        let storage = tempfile::tempdir().unwrap();
        let home = root.path().join("home");
        std::fs::create_dir_all(home.join(".ssh")).unwrap();
        let upstream = Upstream::new(key());
        let ctx = spawn_test_context(root.path(), storage.path());
        ctx.app().open_db(&storage.path().join("aft.db")).unwrap();
        ctx.update_config(|config| {
            crate::local_secret::setting::enable_for_test(config);
            config.bash.env.insert(
                "SSH_AUTH_SOCK".into(),
                upstream.socket.to_str().unwrap().into(),
            );
        });
        Self {
            root,
            storage,
            home,
            host: key(),
            upstream,
            ctx,
            cards: Arc::default(),
        }
    }

    pub(crate) fn known_hosts(&self) -> PathBuf {
        self.home.join(".ssh/known_hosts")
    }

    pub(crate) fn known_hosts_line(&self) -> String {
        let key = self.host.public_key().to_openssh().unwrap();
        format!("example.com {key}\n")
    }

    /// Run `calls` as an admitted agent. `plan` decides which known-hosts files
    /// count; without one, the call's own unsandboxed plan does.
    pub(super) fn admitted(
        &self,
        plan: Option<crate::sandbox_spawn::SpawnPlan>,
        calls: impl FnOnce(),
    ) {
        let (_lost, lost) = tokio::sync::watch::channel(false);
        self.admitted_by((self.cards.clone(), lost), plan, calls);
    }

    /// Like `admitted`, but `route` answers the cards.
    pub(crate) fn admitted_by(
        &self,
        (consent, lost): approval::ConsentRoute,
        plan: Option<crate::sandbox_spawn::SpawnPlan>,
        calls: impl FnOnce(),
    ) {
        let setup = crate::bash_background::secrets::SshTestSetup {
            consent,
            vault: Arc::new(crate::local_secret::statement::fake::StrictVault::default()),
            lost,
            home: self.home.clone(),
            known_hosts_plan: plan,
            client: Some((
                crate::local_secret::trusted_binary::TrustedBinary::test_fixture_image(),
                Login {
                    target: crate::local_secret::statement::SshTarget {
                        user: "alice".into(),
                        host: "example.com".into(),
                        port: 22,
                    },
                    argv: vec!["ssh".into(), "alice@example.com".into()],
                    cwd: self.root.path().to_owned(),
                    identity_files: Vec::new(),
                },
            )),
        };
        crate::subc::with_secret_identity_for_test(
            self.root.path(),
            stamp(self.root.path()),
            || crate::bash_background::secrets::with_ssh_test_setup(setup, calls),
        );
    }

    /// Start one call and return its task and where its client writes the outcome.
    pub(crate) fn start(&self, name: &str, env: &[(&str, &Path)]) -> (String, PathBuf) {
        self.start_then(name, env, "")
    }

    /// Like `start`, but the command goes on with `rest` after its client.
    pub(super) fn start_then(
        &self,
        name: &str,
        env: &[(&str, &Path)],
        rest: &str,
    ) -> (String, PathBuf) {
        self.start_then_with_timeout(name, env, rest, 30_000)
    }

    pub(super) fn start_then_with_timeout(
        &self,
        name: &str,
        env: &[(&str, &Path)],
        rest: &str,
        timeout_ms: u64,
    ) -> (String, PathBuf) {
        let (mut request, result) = self.login_request(name, rest, timeout_ms, true, false);
        for (name, value) in env {
            request.params["params"]["env"][*name] = json!(value);
        }
        let response = handle(&request, &self.ctx);
        assert!(response.success, "{:?}", response.data);
        let task = response.data["task_id"].as_str().unwrap().to_owned();
        (task, result)
    }

    pub(super) fn login_request(
        &self,
        name: &str,
        rest: &str,
        timeout_ms: u64,
        background: bool,
        via_git: bool,
    ) -> (RawRequest, PathBuf) {
        let result = self.root.path().join(name);
        std::fs::write(
            result.with_extension("host"),
            self.host
                .to_openssh(ssh_key::LineEnding::LF)
                .unwrap()
                .as_bytes(),
        )
        .unwrap();
        let image = crate::local_secret::trusted_binary::TrustedBinary::test_fixture_image();
        let client = format!(
            "'{}' --exact local_secret::bash_ssh_tests::local_ssh_client --nocapture",
            image.path().display().to_string().replace('\'', "'\\''")
        );
        let command = if via_git {
            let script = result.with_extension("ssh");
            // Git reads stdout as its wire protocol, so the fixture's test
            // harness writes to stderr. The script itself keeps stdout open
            // until the login fails: Git gives up as soon as it's closed.
            std::fs::write(&script, format!("#!/bin/sh\n{client} >&2\nexit $?\n")).unwrap();
            format!(
                "GIT_SSH_COMMAND='sh ./{}.ssh' GIT_SSH_VARIANT=ssh git ls-remote ssh://alice@example.com/repo{rest}",
                name
            )
        } else {
            format!("{client}{rest}")
        };
        let command = format!("echo starting-login; {command}");
        let mut request = spawn_test_request("ssh-wiring", &command, background);
        if !background {
            request.params["params"]["wait"] = json!(true);
        }
        request.params["params"]["timeout"] = json!(timeout_ms);
        request.params["params"]["env"] = json!({"AFT_SSH_WIRING_RESULT":result});
        (request, result)
    }

    pub(crate) fn outcome(&self, task: &str, result: &Path) -> String {
        wait_for_file(result, &self.ctx, task, self.root.path());
        std::fs::read_to_string(result).unwrap()
    }

    pub(crate) fn finish(&self, task: &str, result: &Path) {
        std::fs::write(result.with_extension("release"), b"go").unwrap();
        await_terminal(&self.ctx, self.root.path(), task);
    }
}

#[test]
fn local_ssh_bash_wiring_lists_signs_isolates_and_cleans_up() {
    let wiring = Wiring::new();
    std::fs::write(wiring.known_hosts(), wiring.known_hosts_line()).unwrap();
    let mut calls = Vec::new();
    let mut sockets: Vec<PathBuf> = Vec::new();
    wiring.admitted(None, || {
        for index in 0..2 {
            let other = sockets
                .first()
                .map(|socket| ("AFT_SSH_WIRING_OTHER", socket.as_path()));
            let (task, result) = wiring.start(&format!("call-{index}"), other.as_slice());
            assert_eq!(wiring.outcome(&task, &result), "verified");
            let socket =
                PathBuf::from(std::fs::read_to_string(result.with_extension("socket")).unwrap());
            assert!(socket.exists());
            assert_ne!(socket, wiring.upstream.socket);
            sockets.push(socket);
            calls.push((task, result));
        }
    });
    assert_ne!(sockets[0], sockets[1]);
    assert_eq!(wiring.upstream.signs.load(Ordering::SeqCst), 2);
    assert_eq!(
        wiring.cards.0.lock().unwrap().len(),
        2,
        "each once approval must reach the broker"
    );
    for ((task, result), socket) in calls.iter().zip(&sockets) {
        wiring.finish(task, result);
        assert!(!socket.exists());
        assert!(!socket.parent().unwrap().exists());
    }
}

#[test]
fn local_ssh_card_log_names_the_bash_task_that_got_nothing() {
    let wiring = Wiring::new();
    std::fs::write(wiring.known_hosts(), wiring.known_hosts_line()).unwrap();
    wiring
        .cards
        .1
        .lock()
        .unwrap()
        .insert("answered_choice_id".into(), json!("decline"));
    let mut task = String::new();
    let (_, lines) = crate::logging::capture_log_lines(|| {
        wiring.admitted(None, || {
            task = wiring.start("declined", &[]).0;
            await_terminal(&wiring.ctx, wiring.root.path(), &task);
        });
    });
    let expected = format!(
        "INFO approval card gave nothing: reason=declined code=secret_not_approved kind=ssh request_id=ssh-wire-1 task_id={task}"
    );
    let cards = lines
        .iter()
        .filter(|line| line.contains("approval card"))
        .collect::<Vec<_>>();
    assert_eq!(cards, [&expected]);
    assert_eq!(wiring.upstream.signs.load(Ordering::SeqCst), 0);
}

#[test]
fn local_ssh_server_added_by_a_call_is_known_only_to_later_calls() {
    use crate::config::SandboxMode;
    let writable = tempfile::tempdir().unwrap();
    let plan =
        |mode| aft_engine::local_secret::trusted_binary::plan_for_test(mode, writable.path());
    for (name, plan) in [
        ("unsandboxed", None),
        ("standard", Some(plan(SandboxMode::Standard))),
        ("strict", Some(plan(SandboxMode::Strict))),
    ] {
        let wiring = Wiring::new();
        std::fs::write(
            wiring.root.path().join("adding.line"),
            wiring.known_hosts_line(),
        )
        .unwrap();
        let known_hosts = wiring.known_hosts();
        wiring.admitted(plan, || {
            let (task, result) =
                wiring.start("adding", &[("AFT_SSH_WIRING_ADD", known_hosts.as_path())]);
            assert_eq!(wiring.outcome(&task, &result), "refused", "{name}");
            wiring.finish(&task, &result);
            assert!(known_hosts.exists(), "{name}: the client added no server");
            assert_eq!(wiring.upstream.signs.load(Ordering::SeqCst), 0, "{name}");
            assert!(wiring.cards.0.lock().unwrap().is_empty(), "{name}");

            let (task, result) = wiring.start("later", &[]);
            assert_eq!(wiring.outcome(&task, &result), "verified", "{name}");
            wiring.finish(&task, &result);
        });
        assert_eq!(wiring.upstream.signs.load(Ordering::SeqCst), 1, "{name}");
        assert_eq!(wiring.cards.0.lock().unwrap().len(), 1, "{name}");
    }
}

#[cfg(target_os = "macos")]
#[test]
fn local_ssh_strict_seatbelt_call_connects_to_its_agent() {
    let root = tempfile::tempdir().unwrap();
    let storage = tempfile::tempdir().unwrap();
    let launcher = cortexkit_test_support::cargo_profile_dir_of(&std::env::current_exe().unwrap())
        .unwrap()
        .join("aft");
    assert!(launcher.is_file(), "native aft launcher must be built");
    let _launcher = crate::sandbox_spawn::install_sandbox_launcher_for_test(root.path(), launcher);
    let ctx = spawn_test_context(root.path(), storage.path());
    ctx.update_config(|config| {
        crate::local_secret::setting::enable_for_test(config);
        config.sandbox.profile.head = crate::config::SandboxMode::Strict;
    });
    let request = spawn_test_request("ssh-seatbelt", "/usr/bin/ssh-add -l >/dev/null 2>&1; result=$?; test $result -eq 1 && test -S \"$SSH_AUTH_SOCK\" && printf 'live-agent-connected\\n'", false);
    let stamp = serde_json::from_value(json!({
        "owner":{"kind":"reserved","module_id":aft_base::prefrontal::MODULE_ID},
        "ref":root.path().to_str().unwrap(),"scope_epoch":1,"kind":"head","owner_authorized":true
    }))
    .unwrap();
    let response =
        crate::subc::with_secret_identity_for_test(root.path(), stamp, || handle(&request, &ctx));
    assert!(response.success, "{:?}", response.data);
    let task = response.data["task_id"].as_str().unwrap();
    await_terminal(&ctx, root.path(), task);
    let storage = crate::bash_background::task_storage_dir(&ctx);
    let status = ctx
        .bash_background()
        .status(
            task,
            "sandbox-spawn-test",
            Some(root.path()),
            Some(&storage),
            4096,
        )
        .unwrap();
    assert!(
        status.sandbox_native && !status.sandbox_unavailable,
        "{status:?}"
    );
    assert_eq!(status.exit_code, Some(0), "{status:?}");
    assert_eq!(
        status.output_preview, "live-agent-connected\n",
        "{status:?}"
    );
}

pub(super) fn spawn_test_context(project_root: &Path, storage_dir: &Path) -> AppContext {
    aft_tools::tools_test_support::test_context(
        Box::new(crate::parser::TreeSitterProvider::new()),
        crate::config::Config {
            project_root: Some(project_root.to_path_buf()),
            storage_dir: Some(storage_dir.to_path_buf()),
            experimental_bash_background: true,
            ..crate::config::Config::default()
        },
    )
}

pub(super) fn spawn_test_request(id: &str, command: &str, background: bool) -> RawRequest {
    serde_json::from_value(json!({
        "id": id,
        "command": "bash",
        "session_id": "sandbox-spawn-test",
        "params": {"command": command, "background": background, "compressed": false}
    }))
    .unwrap()
}
