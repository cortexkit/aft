//! The shared daemon connection when its callers are on runtimes that end with
//! one command, as an ssh login's does. Everything between the caller and the
//! socket is the production code, the client library included; only the daemon
//! is a stand-in.

use super::*;
use crate::local_secret::approval::{self, Broker};
use crate::local_secret::cards;
use crate::secret::vault::Material;
use aft_net::local_secret::authorization::Authorization;
use aft_net::local_secret::custody::{ApprovalFuture, Credential};
use aft_net::local_secret::operations::{
    Context, CredentialHelper, SshKey, SshSignRequest, SshSigner,
};
use aft_net::local_secret::statement::{ProxyTarget, SshTarget};
use subc_protocol::Priority;
use subc_transport::connection_file::{self, ConnectionInfo, Endpoint};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::watch;

/// How soon a healthy connection must carry a card. A dead one fails only at
/// the call's own limit, which these tests set to [`UNARY_TIMEOUT`].
const PROMPT: Duration = Duration::from_secs(1);
const KEY: [u8; subc_transport::KEY_LEN] = [0x24; subc_transport::KEY_LEN];
const DAEMON_ID: [u8; subc_transport::DAEMON_ID_LEN] = [0x42; subc_transport::DAEMON_ID_LEN];
const VERSION: &str = "0.39.0";
const CHILD: &str = "AFT_TEST_CONSENT_RUNTIME_CHILD";

/// Run the calling test in a process of its own: the module identity and the
/// installed transport are process-wide. True inside that process.
fn in_own_process(test: &str) -> bool {
    if std::env::var_os(CHILD).is_some() {
        return true;
    }
    let module = module_path!().split_once("::").unwrap().1;
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", &format!("{module}::{test}"), "--nocapture"])
        .env(CHILD, "1")
        .env(subc_protocol::SUBC_MODULE_ID_ENV, "aft")
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success() && stdout.contains("1 passed"),
        "{test}: {:?}\n{stdout}\n{}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
    false
}

/// What the daemon does with a new connection.
#[derive(Clone, Copy, PartialEq)]
enum Accept {
    Serve,
    Refuse,
    /// Leave the client waiting for the handshake.
    Stall,
}

#[derive(Default)]
struct Seen {
    refused: usize,
    stalled: usize,
    stalled_closed: usize,
    served: usize,
    /// The connection and method of each card request.
    calls: Vec<(usize, String)>,
}

impl Seen {
    /// How many connections carried a request about a card. AFT asks on others
    /// what the vault can do.
    #[cfg(unix)]
    fn card_connections(&self) -> usize {
        let numbers: std::collections::BTreeSet<_> = self
            .calls
            .iter()
            .map(|(connection, _)| connection)
            .collect();
        numbers.len()
    }

    fn count(&self, method: &str) -> usize {
        self.calls.iter().filter(|(_, name)| name == method).count()
    }
}

struct Daemon {
    path: PathBuf,
    _directory: tempfile::TempDir,
    seen: Arc<StdMutex<Seen>>,
    accept: watch::Sender<Accept>,
    disconnect: watch::Sender<()>,
    /// Whether `consent.request` is answered.
    filing: watch::Sender<bool>,
    /// Whether a filed card has its answer.
    answered: watch::Sender<bool>,
    /// The card whose answer is no.
    declined: watch::Sender<Option<&'static str>>,
}

impl Daemon {
    fn start() -> Self {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("connection.json");
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        connection_file::write_atomic(
            &path,
            &ConnectionInfo {
                schema: connection_file::SCHEMA_VERSION,
                wire_version: Some(subc_protocol::PROTOCOL_VERSION),
                endpoints: vec![Endpoint {
                    host: "127.0.0.1".into(),
                    port: listener.local_addr().unwrap().port(),
                }],
                key: KEY.to_vec(),
                daemon_id: DAEMON_ID,
                pid: std::process::id(),
                daemon_ver: VERSION.into(),
            },
        )
        .unwrap();
        let daemon = Self {
            path,
            _directory: directory,
            seen: Arc::default(),
            accept: watch::channel(Accept::Serve).0,
            disconnect: watch::channel(()).0,
            filing: watch::channel(true).0,
            answered: watch::channel(true).0,
            declined: watch::channel(None).0,
        };
        let seen = Arc::clone(&daemon.seen);
        let accept = daemon.accept.subscribe();
        let disconnect = daemon.disconnect.clone();
        let filing = daemon.filing.clone();
        let answered = daemon.answered.clone();
        let declined = daemon.declined.clone();
        long_lived_runtime().spawn(async move {
            let listener = TcpListener::from_std(listener).unwrap();
            loop {
                let (mut stream, _) = listener.accept().await.unwrap();
                let accept = *accept.borrow();
                match accept {
                    Accept::Refuse => seen.lock().unwrap().refused += 1,
                    Accept::Stall => {
                        seen.lock().unwrap().stalled += 1;
                        let seen = Arc::clone(&seen);
                        tokio::spawn(async move {
                            let _ = tokio::io::copy(&mut stream, &mut tokio::io::sink()).await;
                            seen.lock().unwrap().stalled_closed += 1;
                        });
                    }
                    Accept::Serve => {
                        let connection = Connection {
                            seen: Arc::clone(&seen),
                            disconnect: disconnect.subscribe(),
                            filing: filing.subscribe(),
                            answered: answered.subscribe(),
                            declined: declined.subscribe(),
                        };
                        tokio::spawn(connection.serve(stream));
                    }
                }
            }
        });
        daemon
    }

    fn calls(&self, method: &str) -> usize {
        self.seen.lock().unwrap().count(method)
    }

    fn wait(&self, what: &str, limit: Duration, reached: impl Fn(&Seen) -> bool) {
        let deadline = Instant::now() + limit;
        while !reached(&self.seen.lock().unwrap()) {
            assert!(Instant::now() < deadline, "the daemon did not see {what}");
            std::thread::sleep(Duration::from_millis(5));
        }
    }
}

struct Connection {
    seen: Arc<StdMutex<Seen>>,
    disconnect: watch::Receiver<()>,
    filing: watch::Receiver<bool>,
    answered: watch::Receiver<bool>,
    declined: watch::Receiver<Option<&'static str>>,
}

impl Connection {
    async fn serve(mut self, mut stream: TcpStream) {
        subc_transport::authenticate_server(&mut stream, &KEY, &DAEMON_ID, VERSION, UNARY_TIMEOUT)
            .await
            .unwrap();
        let connection = {
            let mut seen = self.seen.lock().unwrap();
            seen.served += 1;
            seen.served
        };
        let mut routes = 0;
        loop {
            let request = tokio::select! {
                _ = self.disconnect.changed() => return,
                request = aft_base::subc_fake::read_frame(&mut stream) => match request {
                    Ok(Some(request)) => request,
                    _ => return,
                },
            };
            if request.header.ty != FrameType::Request {
                continue;
            }
            let body: Value = serde_json::from_slice(&request.body).unwrap();
            let reply = if body["op"] == "route.open" {
                routes += 1;
                json!({"op":"route.open","route_channel":routes,"route_epoch":1})
            } else if body["op"] == "catalog.list" {
                // AFT asks what Cingulate can do. This one offers nothing extra.
                aft_base::subc_fake::catalog_reply(&body, 1, &json!([]))
            } else {
                let method = body["method"].as_str().unwrap();
                let number = {
                    let mut seen = self.seen.lock().unwrap();
                    seen.calls.push((connection, method.to_owned()));
                    seen.count(method)
                };
                match method {
                    "consent.request" => {
                        let _ = self.filing.wait_for(|filing| *filing).await;
                        json!({"result":{"elicitation_id":format!("el_{number}")}})
                    }
                    "consent.get" | "consent.await" if *self.answered.borrow() => {
                        let card = body["params"]["elicitation_id"].as_str();
                        let declined = card.is_some() && *self.declined.borrow() == card;
                        json!({"result":{
                            "kind":"consent","state":"answered",
                            "answered_choice_id":if declined { "decline" } else { "once" }
                        }})
                    }
                    "consent.get" | "consent.await" => {
                        json!({"result":{"kind":"consent","state":"pending"}})
                    }
                    "consent.withdraw" => json!({"result":{"state":"withdrawn"}}),
                    _ => json!({"result":{}}),
                }
            };
            let reply = subc_protocol::Frame::build_with_version(
                request.header.ver,
                FrameType::Response,
                Flags::new(false, Priority::Interactive, false),
                request.header.channel,
                request.header.epoch,
                request.header.corr,
                serde_json::to_vec(&reply).unwrap(),
            )
            .unwrap();
            if subc_transport::write_frame(&mut stream, &reply)
                .await
                .is_err()
            {
                return;
            }
        }
    }
}

/// A runtime that keeps running on a thread of its own, as the daemon's does.
fn long_lived_runtime() -> tokio::runtime::Handle {
    let (send, receive) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        send.send(runtime.handle().clone()).unwrap();
        runtime.block_on(std::future::pending::<()>());
    });
    receive.recv().unwrap()
}

/// Run one command's work on a runtime that ends with it.
fn one_command<T>(work: impl Future<Output = T>) -> T {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(work)
}

struct Installed {
    daemon: Daemon,
    transport: Arc<dyn ConsentTransport>,
    runtime: tokio::runtime::Handle,
}

/// Install the production transport the way the module's frame loop does.
fn install() -> Installed {
    // The guard would remove the identity again; this process has one test.
    std::mem::forget(crate::launch_nonce::install_for_tests(Some("runtime-test")));
    let daemon = Daemon::start();
    let runtime = long_lived_runtime();
    {
        let _entered = runtime.enter();
        install_subc_transport(&daemon.path, &aft_engine::context::App::default_shared());
        approval::ready_without_recovery();
    }
    Installed {
        daemon,
        transport: transport().unwrap(),
        runtime,
    }
}

fn scope() -> subc_protocol::scope::ScopeStamp {
    serde_json::from_value(json!({
        "owner":{"kind":"reserved","module_id":"prefrontal-core"},
        "kind":"worker","ref":"worker","scope_epoch":7,"owner_authorized":true
    }))
    .unwrap()
}

impl Installed {
    fn file_card(&self) -> ConsentFuture {
        let stamp = scope();
        self.transport.call(ConsentCall::new(
            ScopeSelector::new(stamp.owner, stamp.scope_ref, Some(stamp.scope_epoch)),
            PathBuf::from("/project"),
            "session".into(),
            "consent.request",
            json!({}),
            UNARY_TIMEOUT,
        ))
    }

    async fn assert_card_is_prompt(&self, which: &str) {
        let filed = tokio::time::timeout(PROMPT, self.file_card())
            .await
            .unwrap_or_else(|_| panic!("the {which} card did not reach the daemon"));
        filed.unwrap_or_else(|error| panic!("the {which} card failed: {error:?}"));
    }
}

#[test]
fn two_commands_in_a_row_both_file_their_card() {
    if !in_own_process("two_commands_in_a_row_both_file_their_card") {
        return;
    }
    let installed = install();
    one_command(installed.assert_card_is_prompt("first command's"));
    one_command(installed.assert_card_is_prompt("second command's"));
    let seen = installed.daemon.seen.lock().unwrap();
    assert_eq!((seen.count("consent.request"), seen.served), (2, 1));
}

/// Losing the connection must not hand it to the next caller either: once the
/// client's own reconnect attempts have run out, whoever calls next opens it.
#[test]
fn a_command_that_reopens_a_lost_connection_does_not_take_it_along() {
    if !in_own_process("a_command_that_reopens_a_lost_connection_does_not_take_it_along") {
        return;
    }
    let installed = install();
    one_command(installed.assert_card_is_prompt("first command's"));

    installed.daemon.accept.send_replace(Accept::Refuse);
    installed.daemon.disconnect.send_replace(());
    let attempts = subc_client_rs::RetryBackoff::default().max_attempts;
    installed
        .daemon
        .wait("every reconnect attempt", Duration::from_secs(20), |seen| {
            seen.refused == attempts
        });
    installed.daemon.accept.send_replace(Accept::Serve);

    one_command(installed.assert_card_is_prompt("reopening command's"));
    one_command(installed.assert_card_is_prompt("following command's"));
    let seen = installed.daemon.seen.lock().unwrap();
    assert_eq!((seen.count("consent.request"), seen.served), (3, 2));
}

#[test]
fn a_command_that_ends_while_the_connection_opens_leaves_nothing_behind() {
    if !in_own_process("a_command_that_ends_while_the_connection_opens_leaves_nothing_behind") {
        return;
    }
    let installed = install();
    let daemon = &installed.daemon;
    daemon.accept.send_replace(Accept::Stall);
    one_command(async {
        tokio::select! {
            result = installed.file_card() => panic!("the card was filed: {result:?}"),
            () = until(|| daemon.seen.lock().unwrap().stalled == 1) => {}
        }
    });
    daemon.accept.send_replace(Accept::Serve);

    one_command(installed.assert_card_is_prompt("next command's"));
    one_command(installed.assert_card_is_prompt("following command's"));
    daemon.wait("the half-open connection close", PROMPT, |seen| {
        seen.stalled_closed == 1
    });
    assert_eq!(daemon.seen.lock().unwrap().served, 1);
}

async fn until(reached: impl Fn() -> bool) {
    while !reached() {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

struct Sources;

impl SshSigner for Sources {
    fn agent_sign<'a>(&'a self, _: &'a [u8], _: &'a [u8]) -> ApprovalFuture<'a, Material> {
        Box::pin(async { Ok(Material::new(b"signature".to_vec())) })
    }
    fn file_sign<'a>(
        &'a self,
        _: &'a str,
        _: &'a [u8],
        _: &'a [u8],
        _: Material,
    ) -> ApprovalFuture<'a, Material> {
        unreachable!("the key is in the user's ssh agent")
    }
}

impl CredentialHelper for Sources {
    fn configured(&self) -> bool {
        false
    }
    fn fill<'a>(
        &'a self,
        _: &'a ProxyTarget,
        _: &'a str,
    ) -> ApprovalFuture<'a, Option<Credential>> {
        unreachable!("an ssh login needs no git credential")
    }
}

impl crate::secret::vault::SecretUseTransport for Sources {
    fn secret_use(&self, _: Value) -> Result<zeroize::Zeroizing<Vec<u8>>, String> {
        unreachable!("the key is in the user's ssh agent")
    }
}

/// One ssh login, from the signing request to the delivered signature.
async fn ssh_login(db: cards::CardDb) {
    let context = Context {
        stamp: scope(),
        project_root: PathBuf::from("/project"),
        session: "session".into(),
        task_id: None,
        approval_waits: None,
        argv: vec!["ssh".into(), "alice@example.test".into()],
        workdir: "/project".into(),
        purpose: String::new(),
    };
    let (consent, lost) = approval::production_consent(&context).unwrap();
    let authorization = Arc::new(Authorization::new(&context.stamp));
    let sources = Arc::new(Sources);
    let broker = Broker::new(
        context,
        db,
        authorization,
        consent,
        sources.clone(),
        sources.clone(),
        sources,
        lost,
    );
    let request = SshSignRequest {
        source: SshKey::Agent,
        public_key: b"public".to_vec(),
        data: b"userauth".to_vec(),
        target: SshTarget {
            user: "alice".into(),
            host: "example.test".into(),
            port: 22,
        },
    };
    let signature = broker.ssh_sign(request).await.unwrap();
    signature.deliver(|_| ()).await.unwrap();
}

fn card_db(directory: &tempfile::TempDir) -> cards::CardDb {
    Arc::new(crate::db::DbMutex::new(
        crate::db::open(&directory.path().join("aft.db")).unwrap(),
    ))
}

#[test]
fn an_ordinary_card_works_after_ssh_logins() {
    if !in_own_process("an_ordinary_card_works_after_ssh_logins") {
        return;
    }
    let installed = install();
    let directory = tempfile::tempdir().unwrap();
    let db = card_db(&directory);
    for login in ["first", "second"] {
        one_command(async {
            tokio::time::timeout(PROMPT, ssh_login(Arc::clone(&db)))
                .await
                .unwrap_or_else(|_| panic!("the {login} ssh login got no answer"));
        });
    }
    // File-access and shell cards come from the daemon's own runtime.
    installed
        .runtime
        .block_on(installed.assert_card_is_prompt("ordinary"));
    assert_eq!(installed.daemon.calls("consent.request"), 3);
}

/// A command can end while its card is on the phone, or while the card is
/// still being filed. Nobody can use the answer then, so the card must go.
#[test]
fn a_command_that_ends_takes_its_open_ssh_card_back() {
    if !in_own_process("a_command_that_ends_takes_its_open_ssh_card_back") {
        return;
    }
    let installed = install();
    let daemon = &installed.daemon;
    let directory = tempfile::tempdir().unwrap();
    let db = card_db(&directory);
    let end_command_at = |step: &'static str| {
        let before = daemon.calls(step);
        one_command(async {
            tokio::select! {
                () = ssh_login(Arc::clone(&db)) => panic!("nobody answered the card"),
                () = until(|| daemon.calls(step) > before) => {}
            }
        });
    };

    daemon.answered.send_replace(false);
    end_command_at("consent.get");
    daemon.wait("the shown card's withdrawal", PROMPT, |seen| {
        seen.count("consent.withdraw") == 1
    });

    daemon.filing.send_replace(false);
    end_command_at("consent.request");
    daemon.filing.send_replace(true);
    daemon.wait("the late card's withdrawal", PROMPT, |seen| {
        seen.count("consent.withdraw") == 2
    });

    let deadline = Instant::now() + PROMPT;
    while cards::has_pending(&db.lock().unwrap()).unwrap() {
        assert!(Instant::now() < deadline, "a withdrawn card stayed saved");
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// The production approval route of one command.
#[cfg(unix)]
fn route_of(root: &Path) -> aft_engine::local_secret::approval::ConsentRoute {
    approval::production_consent(&Context {
        stamp: crate::local_secret::bash_ssh_tests::stamp(root),
        project_root: root.to_owned(),
        session: "session".into(),
        task_id: None,
        approval_waits: None,
        argv: Vec::new(),
        workdir: String::new(),
        purpose: String::new(),
    })
    .unwrap()
}

#[cfg(unix)]
fn declined(program: crate::local_secret::refusal::Program) -> String {
    crate::local_secret::refusal::Refusal::SecretDeclined { program }.render()
}

/// Six bash calls in one AFT, one after another. Each one's client is a process of
/// its own, and asks an agent that ends with the call.
#[cfg(unix)]
#[test]
fn six_ssh_commands_in_a_row_each_get_their_own_answer() {
    use crate::local_secret::bash_ssh_tests::{await_terminal, Wiring};
    use crate::local_secret::finished_result_tests::preview;
    if !in_own_process("six_ssh_commands_in_a_row_each_get_their_own_answer") {
        return;
    }
    let installed = install();
    installed.daemon.declined.send_replace(Some("el_3"));
    let wiring = Wiring::new();
    let root = wiring.root.path();
    std::fs::write(wiring.known_hosts(), wiring.known_hosts_line()).unwrap();
    for number in 1..=6 {
        wiring.admitted_by(route_of(root), None, || {
            let (task, result) = wiring.start(&format!("login-{number}"), &[]);
            if number == 3 {
                await_terminal(&wiring.ctx, root, &task);
                assert!(!result.exists(), "a declined login got a signature");
                let line = declined(crate::local_secret::refusal::Program::Ssh);
                let output = preview(&wiring.ctx, &task);
                assert!(output.contains(&line), "{output}");
            } else {
                assert_eq!(wiring.outcome(&task, &result), "verified", "{number}");
                wiring.finish(&task, &result);
            }
        });
        assert_eq!(installed.daemon.calls("consent.request"), number);
    }
    let signs = wiring
        .upstream
        .signs
        .load(std::sync::atomic::Ordering::SeqCst);
    assert_eq!(signs, 5);
    // A login that waited for a dead connection would have opened another one.
    assert_eq!(installed.daemon.seen.lock().unwrap().card_connections(), 1);
}

#[cfg(target_os = "linux")]
#[test]
fn six_git_commands_in_a_row_each_get_their_own_answer() {
    use crate::local_secret::bash_ssh_tests::await_terminal;
    use crate::local_secret::finished_result_tests::{preview, GitCalls};
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[derive(Default)]
    struct SavedLogin(AtomicUsize);
    impl CredentialHelper for SavedLogin {
        fn configured(&self) -> bool {
            true
        }
        fn fill<'a>(
            &'a self,
            _: &'a ProxyTarget,
            _: &'a str,
        ) -> ApprovalFuture<'a, Option<Credential>> {
            self.0.fetch_add(1, Ordering::SeqCst);
            Box::pin(async {
                Ok(Some(Credential {
                    username: zeroize::Zeroizing::new(b"alice".to_vec()),
                    password: Material::new(b"invented-password".to_vec()),
                }))
            })
        }
    }

    if !in_own_process("six_git_commands_in_a_row_each_get_their_own_answer") {
        return;
    }
    let installed = install();
    installed.daemon.declined.send_replace(Some("el_3"));
    let git = GitCalls::new();
    let root = git.root.path();
    let logins = Arc::new(SavedLogin::default());
    for number in 1..=6 {
        git.admitted(|| {
            let task = git.start(route_of(root), logins.clone(), "");
            await_terminal(&git.ctx, root, &task);
            let line = declined(crate::local_secret::refusal::Program::Git);
            let output = preview(&git.ctx, &task);
            assert_eq!(output.contains(&line), number == 3, "{number}: {output}");
        });
        assert_eq!(installed.daemon.calls("consent.request"), number);
        let allowed = number - usize::from(number >= 3);
        assert_eq!(logins.0.load(Ordering::SeqCst), allowed, "{number}");
    }
    assert_eq!(installed.daemon.seen.lock().unwrap().card_connections(), 1);
}

/// Every everyday card and every sandbox escape asks what Cingulate can do.
/// Only Unix offers to always allow a sandbox escape.
#[cfg(unix)]
#[tokio::test]
async fn cingulates_capabilities_are_read_without_the_whole_module_list() {
    let entry = |id: &str| {
        json!({"module_id":id, "state":"running", "roles":[], "control_ops":[], "capabilities":{
            "provides":[presence::CAPABILITY, sandbox_escape::ALWAYS_CAPABILITY], "requires":[]}})
    };
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("connection.json");
    let modules = vec![entry("other"), entry(CINGULATE_MODULE_ID)];
    let daemon = aft_base::subc_fake::ListDaemon::start(&path, modules).await;
    let consumer = subc_client_rs::SubcConsumer::connect(&path, Default::default())
        .await
        .unwrap();
    let transport = Arc::new(SubcConsentTransport::new(path));
    *transport.consumer.lock().await = Some(Arc::new(consumer));
    let consent = SharedSubcConsent(transport);
    for older_daemon in [false, true] {
        if older_daemon {
            daemon.ignore_the_named_module();
        }
        assert!(consent.supports_card_presence(UNARY_TIMEOUT).await);
        assert!(consent.sandbox_escape_always().await);
        let asked = daemon.requests();
        assert!(!asked.is_empty());
        assert!(
            asked
                .iter()
                .all(|module| module.as_deref() == Some(CINGULATE_MODULE_ID)),
            "{asked:?}"
        );
    }

    // Another module's capability doesn't count.
    daemon.publish(vec![entry("other")]);
    assert!(!consent.supports_card_presence(UNARY_TIMEOUT).await);
}

#[tokio::test]
async fn partly_read_capability_is_read_from_cingulates_live_entry() {
    let entry = |id: &str, provides: Vec<&str>| {
        json!({"module_id":id, "state":"running", "roles":[], "control_ops":[], "capabilities":{
            "provides": provides, "requires":[]}})
    };
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("connection.json");
    let modules = vec![
        entry("other", vec![sandbox_escape::PARTLY_READ_CAPABILITY]),
        entry(
            CINGULATE_MODULE_ID,
            vec![sandbox_escape::PARTLY_READ_CAPABILITY],
        ),
    ];
    let daemon = aft_base::subc_fake::ListDaemon::start(&path, modules).await;
    let consumer = subc_client_rs::SubcConsumer::connect(&path, Default::default())
        .await
        .unwrap();
    let transport = Arc::new(SubcConsentTransport::new(path));
    *transport.consumer.lock().await = Some(Arc::new(consumer));
    let consent = SharedSubcConsent(transport);
    assert!(consent.sandbox_escape_partly_read().await);

    // An entry without the capability doesn't enable it, nor another module's.
    daemon.publish(vec![entry(CINGULATE_MODULE_ID, vec![])]);
    assert!(!consent.sandbox_escape_partly_read().await);
    daemon.publish(vec![entry(
        "other",
        vec![sandbox_escape::PARTLY_READ_CAPABILITY],
    )]);
    assert!(!consent.sandbox_escape_partly_read().await);
}
