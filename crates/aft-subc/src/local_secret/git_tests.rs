use crate::local_secret::statement::fake::{Duration as VaultDuration, Record, StrictVault};
use crate::local_secret::{cards, statement};
use crate::secret::vault::{Material, SecretUseTransport};
use aft_engine::local_secret::approval;
use aft_engine::local_secret::GitSourcesForTest;
use aft_net::secret_proxy::{
    tests::{scope, Client, Server, K1},
    GitApproval, LocalDelivery, ProxyConfig, SecretProxy,
};
use serde_json::{json, Value};
use std::sync::{
    atomic::{AtomicUsize, Ordering},
    Arc, Mutex as StdMutex,
};
use zeroize::Zeroizing;

#[path = "git_restart_tests.rs"]
mod restart;

const FETCH: &str = "/org/repo.git/info/refs?service=git-upload-pack";
const PUSH: &str = "/org/repo.git/info/refs?service=git-receive-pack";

#[derive(Default)]
struct VaultCalls {
    inner: StrictVault,
    calls: StdMutex<Vec<Value>>,
}
impl SecretUseTransport for VaultCalls {
    fn secret_local_use(&self, _: &statement::Request) -> Result<Zeroizing<Vec<u8>>, String> {
        panic!("git is a proxy secret, not a local program");
    }
    fn secret_use(&self, params: Value) -> Result<Zeroizing<Vec<u8>>, String> {
        self.calls.lock().unwrap().push(params.clone());
        self.inner.secret_use(params)
    }
}
struct Cards {
    requests: StdMutex<Vec<Value>>,
    vault: Arc<VaultCalls>,
    choice: &'static str,
}
impl approval::Consent for Cards {
    fn request<'a>(
        &'a self,
        params: Value,
        _: Option<&'a crate::local_secret::sealed_text::SealedText>,
    ) -> approval::ApprovalFuture<'a, String> {
        Box::pin(async move {
            let mut requests = self.requests.lock().unwrap();
            requests.push(params);
            Ok(format!("git-card-{}", requests.len()))
        })
    }
    fn read<'a>(&'a self, id: &'a str, _: bool) -> approval::ApprovalFuture<'a, Value> {
        Box::pin(async move {
            let index = id
                .strip_prefix("git-card-")
                .unwrap()
                .parse::<usize>()
                .unwrap()
                - 1;
            let params = self.requests.lock().unwrap()[index].clone();
            if params["kind"] == "secret_use" {
                let request_id = params["secret_use"]["items"][0]["request_id"]
                    .as_str()
                    .unwrap();
                self.vault
                    .inner
                    .approve(request_id, VaultDuration::Hour)
                    .unwrap();
                return Ok(
                    json!({"kind":"secret_use","state":"answered","secret_use_answer":{"items":[{"request_id":request_id,"decision":"allow"}],"duration":"hour"}}),
                );
            }
            let mut record = crate::local_secret::sealed_text::fixtures::fixture_record();
            record["elicitation_id"] = json!(id);
            record["answered_choice_id"] = json!(self.choice);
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
struct Helper {
    configured: bool,
    empty: bool,
    calls: AtomicUsize,
    cards: Arc<Cards>,
    password: StdMutex<Vec<u8>>,
    /// Runs after the approval, just before the credential is returned.
    before_fill: StdMutex<Option<Box<dyn FnOnce() + Send>>>,
}
impl approval::CredentialHelper for Helper {
    fn configured(&self) -> bool {
        self.configured
    }
    fn fill<'a>(
        &'a self,
        target: &'a statement::ProxyTarget,
        path: &'a str,
    ) -> approval::ApprovalFuture<'a, Option<approval::Credential>> {
        Box::pin(async move {
            assert!(
                !self.cards.requests.lock().unwrap().is_empty(),
                "probe before approval"
            );
            assert_eq!(
                target,
                &statement::ProxyTarget {
                    host: "localhost".into(),
                    path: "org/repo".into()
                }
            );
            assert_eq!(path, "org/repo.git");
            self.calls.fetch_add(1, Ordering::SeqCst);
            if let Some(before_fill) = self.before_fill.lock().unwrap().take() {
                before_fill();
            }
            Ok((!self.empty).then(|| approval::Credential {
                username: Zeroizing::new(b"alice".to_vec()),
                password: Material::new(self.password.lock().unwrap().clone()),
            }))
        })
    }
}
struct Fixture {
    proxy: SecretProxy,
    server: Server,
    client: Client,
    cards: Arc<Cards>,
    helper: Arc<Helper>,
    vault: Arc<VaultCalls>,
    _root: tempfile::TempDir,
    _lost: tokio::sync::watch::Sender<bool>,
    sources: Arc<dyn GitApproval>,
}
impl Fixture {
    async fn new(
        mode: &'static str,
        configured: bool,
        empty: bool,
        verified: bool,
        records: usize,
        choice: &'static str,
    ) -> Self {
        Self::new_with_source(mode, configured, empty, verified, records, choice, true).await
    }

    async fn new_with_source(
        mode: &'static str,
        configured: bool,
        empty: bool,
        verified: bool,
        records: usize,
        choice: &'static str,
        has_source: bool,
    ) -> Self {
        super::approval::install_shell_provider();
        let server = Server::new(mode).await;
        let root = tempfile::tempdir().unwrap();
        let scope = scope("git-proxy");
        let context = approval::Context {
            stamp: scope.stamp().clone(),
            project_root: root.path().to_owned(),
            session: "git-test".into(),
            task_id: Some("bash-git".into()),
            approval_waits: None,
            argv: Vec::new(),
            workdir: String::new(),
            purpose: String::new(),
        };
        let db = Arc::new(crate::db::DbMutex::new(
            crate::db::open(&root.path().join("aft.db")).unwrap(),
        ));
        let vault = Arc::new(VaultCalls::default());
        for _ in 0..records {
            vault
                .inner
                .deposit(Record::Proxy {
                    target: statement::ProxyTarget {
                        host: "localhost".into(),
                        path: "/org/repo.git".into(),
                    },
                    location: "authorization_basic:alice".into(),
                    token: Material::new(K1.to_vec()),
                })
                .unwrap();
        }
        let cards = Arc::new(Cards {
            requests: StdMutex::new(Vec::new()),
            vault: vault.clone(),
            choice,
        });
        let helper = Arc::new(Helper {
            configured,
            empty,
            calls: AtomicUsize::new(0),
            cards: cards.clone(),
            password: StdMutex::new(K1.to_vec()),
            before_fill: StdMutex::new(None),
        });
        let (lost, receiver) = tokio::sync::watch::channel(false);
        let sources = Arc::new(GitSourcesForTest::for_test(
            context,
            db,
            cards.clone(),
            vault.clone(),
            has_source.then(|| helper.clone() as Arc<dyn approval::CredentialHelper>),
            receiver,
        ));
        let local = LocalDelivery::new(
            verified.then(crate::local_secret::trusted_binary::TrustedBinary::test_fixture_image),
        )
        .with_sources(Some(sources.clone()));
        let cfg = ProxyConfig {
            vault: Arc::new(crate::secret::UnavailableVault),
            authorization_scope: scope.clone(),
            lifetime_scope: scope,
            scanned_labels: Vec::new(),
            consent_context: None,
            forbidden_loopback_ports: Vec::new(),
            test_https_port: Some(server.address.port()),
            approval_clock: None,
            origin: "git-proxy".into(),
        };
        let proxy =
            SecretProxy::start_local_for_test(cfg, server.client_tls.clone(), local).unwrap();
        proxy.test_upstream("localhost", server.address);
        let client = Client::spawn(&proxy, &server);
        proxy.arm_command(client.process.id()).unwrap();
        Self {
            proxy,
            server,
            client,
            cards,
            helper,
            vault,
            _root: root,
            _lost: lost,
            sources,
        }
    }
    fn request(&mut self, method: &str, path: &str) -> Value {
        self.client
            .command(json!({"op":"request","method":method,"path":path,"headers":{},"body":""}))
    }
    fn card_count(&self) -> usize {
        self.cards.requests.lock().unwrap().len()
    }
    fn auths(&self) -> Vec<bool> {
        self.server
            .seen
            .lock()
            .iter()
            .map(|request| request["headers"].get("authorization").is_some())
            .collect()
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn git_public_fetch_never_runs_helper_or_vault_or_card() {
    let mut f = Fixture::new("git-public", true, false, true, 1, "once").await;
    f.client.connect(true);
    assert_eq!(f.request("GET", FETCH)["status"], 200);
    assert_eq!(
        f.request("POST", "/org/repo.git/git-upload-pack")["status"],
        200
    );
    assert_eq!(f.auths(), vec![false, false]);
    assert_eq!(f.card_count(), 0);
    assert_eq!(f.helper.calls.load(Ordering::SeqCst), 0);
    assert!(f.vault.calls.lock().unwrap().is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn git_challenge_once_spans_retries_posts_connections_but_not_another_process() {
    let mut f = Fixture::new("git", true, false, true, 1, "once").await;
    f.client.connect(true);
    let response = f.request("GET", PUSH);
    assert_eq!(response["status"], 200, "{response}");
    let text = response["body"].as_str().unwrap();
    assert!(!text.contains(std::str::from_utf8(K1).unwrap()));
    assert!(!text.contains("YWxpY2U6dGVzdC1rZXktMTIzNDU2Nzg="));
    for _ in 0..2 {
        assert_eq!(
            f.request("POST", "/org/repo.git/git-receive-pack")["status"],
            200
        );
    }
    f.client.connect(false);
    assert_eq!(f.request("GET", PUSH)["status"], 200);
    assert_eq!(f.card_count(), 1);
    assert_eq!(f.auths(), vec![false, true, true, true, true]);
    for (method, path) in [
        ("POST", "/org/repo.git/info/lfs/objects/batch"),
        ("GET", "/org/repo"),
        ("GET", "/api/repos/org/repo"),
    ] {
        assert_eq!(f.request(method, path)["status"], 401, "{path}");
        assert!(
            !f.auths().last().unwrap(),
            "cached credential reached {path}"
        );
    }
    assert_eq!(f.card_count(), 1);
    assert_eq!(f.helper.calls.load(Ordering::SeqCst), 1);
    let next = f
        .client
        .command(json!({"op":"new-peer","method":"GET","path":PUSH}));
    assert_eq!(next["status"], 200, "{next}");
    assert_eq!(f.card_count(), 2);
    assert_eq!(f.helper.calls.load(Ordering::SeqCst), 2);
    let cards = f.cards.requests.lock().unwrap();
    let text = cards[0].to_string();
    assert!(
        text.contains("Let Git upload changes to localhost/org/repo with your saved sign-in?"),
        "{text}"
    );
    assert!(
        text.contains("client_child"),
        "the card uses verified peer argv"
    );
    assert!(f.vault.calls.lock().unwrap().is_empty());
}

/// Git sends such headers for `http.extraHeader`, which the command can set.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn git_requests_with_a_credential_ask_for_no_part_other_character_set_or_other_path() {
    let mut f = Fixture::new("git", true, false, true, 1, "once").await;
    f.client.connect(true);
    let headers = json!({"range":"bytes=0-9","if-range":"v1","accept-charset":"utf-16",
        "x-original-url":"/org/other.git"});
    for path in [PUSH, "/org/repo"] {
        f.client
            .command(json!({"op":"request","method":"GET","path":path,"headers":headers}));
    }
    // The challenge, the same request with the credential, and one without it.
    assert_eq!(f.auths(), vec![false, true, false]);
    let seen = f.server.seen.lock();
    let sent = |name: &str| -> Vec<bool> {
        seen.iter()
            .map(|request| request["headers"].get(name).is_some())
            .collect()
    };
    assert_eq!(sent("range"), [true, false, false]);
    assert_eq!(sent("if-range"), [true, false, false]);
    assert_eq!(sent("accept-charset"), [false; 3]);
    assert_eq!(sent("x-original-url"), [true, false, true]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn git_lfs_web_api_and_nonfirst_401_never_acquire_credentials() {
    let mut f = Fixture::new("git", true, false, true, 1, "once").await;
    f.client.connect(true);
    for (method, path) in [
        ("POST", "/org/repo.git/git-receive-pack"),
        ("GET", PUSH),
        ("POST", "/org/repo.git/info/lfs/objects/batch"),
        ("GET", "/org/repo"),
        ("GET", "/api/repos/org/repo"),
    ] {
        let response = f.request(method, path);
        assert_eq!(response["status"], 401, "{response}");
        assert_eq!(response["body"], "original challenge");
    }
    assert_eq!(f.card_count(), 0);
    assert_eq!(f.auths(), vec![false; 5]);
    assert_eq!(f.helper.calls.load(Ordering::SeqCst), 0);
    assert!(f.vault.calls.lock().unwrap().is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn git_unverified_in_session_gets_original_401_without_card_or_source() {
    let mut f = Fixture::new("git", true, false, false, 1, "once").await;
    f.client.connect(true);
    let response = f.request("GET", PUSH);
    assert_eq!(response["status"], 401);
    assert_eq!(response["body"], "original challenge");
    assert_eq!(f.card_count(), 0);
    assert_eq!(f.helper.calls.load(Ordering::SeqCst), 0);
    assert!(f.vault.calls.lock().unwrap().is_empty());
    assert_eq!(
        f.proxy.approval_status(),
        vec![
            crate::local_secret::refusal::Refusal::SecretCallerUnverified {
                program: crate::local_secret::refusal::Program::Git
            }
            .render()
        ]
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn git_sign_in_without_source_explains_the_refusal_but_can_use_the_vault() {
    for (records, status) in [(0, 401), (1, 200)] {
        let mut f =
            Fixture::new_with_source("git", true, false, true, records, "once", false).await;
        f.client.connect(true);
        assert_eq!(f.request("GET", FETCH)["status"], status);
        assert_eq!(f.helper.calls.load(Ordering::SeqCst), 0);
        assert_eq!(f.card_count(), records);
        if records == 0 {
            assert_eq!(f.proxy.approval_status(), ["AFT found no Git that it may run itself to fetch your login. Install Apple's Command Line Tools with \"xcode-select --install\", then run the command again."]);
        } else {
            assert!(f.proxy.approval_status().is_empty());
            assert_eq!(f.auths(), vec![false, true]);
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn git_applied_401_and_403_end_operation_without_retry() {
    for (mode, status) in [("git-reject401", 401), ("git-reject403", 403)] {
        let mut f = Fixture::new(mode, true, false, true, 0, "once").await;
        f.client.connect(true);
        assert_eq!(f.request("GET", PUSH)["status"], status);
        assert_eq!(f.auths(), vec![false, true]);
        assert_eq!(f.card_count(), 1);
        assert_eq!(f.request("GET", PUSH)["status"], status);
        assert_eq!(f.auths(), vec![false, true, false, true]);
        assert_eq!(f.card_count(), 2);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn git_source_c_preserves_request_path_and_hour_covers_fetch_and_push() {
    let mut f = Fixture::new("git", false, false, true, 1, "once").await;
    f.client.connect(true);
    assert_eq!(f.request("GET", PUSH)["status"], 200);
    assert_eq!(f.request("GET", FETCH)["status"], 200);
    assert_eq!(f.card_count(), 1);
    assert_eq!(f.helper.calls.load(Ordering::SeqCst), 0);
    let calls = f.vault.calls.lock().unwrap();
    assert_eq!(calls.len(), 3);
    for params in calls.iter() {
        assert_eq!(
            params["target"],
            json!({"scheme":"https","host":"localhost","path":"/org/repo.git/info/refs"})
        );
        assert!(params.get("name").is_none());
    }
    let cards = f.cards.requests.lock().unwrap();
    assert_eq!(
        cards[0].as_object().unwrap().len(),
        2,
        "source C gets no AFT prose"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn git_empty_helper_falls_through_and_only_an_unasked_not_found_is_silent() {
    for (configured, records) in [(false, 0), (true, 0), (false, 2)] {
        let mut f = Fixture::new("git", configured, true, true, records, "once").await;
        f.client.connect(true);
        let response = f.request("GET", PUSH);
        assert_eq!(response["status"], 401);
        assert_eq!(response["body"], "original challenge");
        assert_eq!(f.card_count(), usize::from(configured));
        assert_eq!(
            f.helper.calls.load(Ordering::SeqCst),
            usize::from(configured)
        );
        assert_eq!(f.vault.calls.lock().unwrap().len(), 1);
        let expected: &[&str] = match (configured, records) {
            (_, 2) => {
                &["The vault has several saved secrets for this request, so nothing was sent."]
            }
            (true, _) => {
                &["Git's credential helper has no login for this site, so nothing was sent."]
            }
            _ => &[],
        };
        assert_eq!(f.proxy.approval_status(), expected);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn git_fetch_rule_does_not_cover_push_and_revocation_stops_cached_credentials() {
    let mut f = Fixture::new("git", true, false, true, 0, "hour").await;
    f.client.connect(true);
    assert_eq!(f.request("GET", FETCH)["status"], 200);
    assert_eq!(f.request("GET", PUSH)["status"], 200);
    assert_eq!(f.card_count(), 2);
    f.sources.authorization().0.revoke();
    assert_eq!(
        f.request("POST", "/org/repo.git/git-receive-pack")["status"],
        401
    );
    assert_eq!(f.auths(), vec![false, true, false, true, false]);
    assert_eq!(f.card_count(), 2);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn git_source_c_basic_header_preserves_colon_and_non_utf8_secret_bytes() {
    let mut f = Fixture::new("git", false, false, true, 0, "once").await;
    f.vault
        .inner
        .deposit(Record::Proxy {
            target: statement::ProxyTarget {
                host: "localhost".into(),
                path: "/org/repo.git".into(),
            },
            location: "authorization_basic:alice".into(),
            token: Material::new(vec![b':', 255]),
        })
        .unwrap();
    f.client.connect(true);
    let response = f.request("GET", PUSH);
    assert_eq!(response["status"], 200);
    let seen = f.server.seen.lock();
    assert!(seen[0]["headers"].get("authorization").is_none());
    assert_eq!(seen[1]["headers"]["authorization"], "Basic YWxpY2U6Ov8=");
    assert!(!response["body"].as_str().unwrap().contains("YWxpY2U6Ov8="));
}

/// Runs one push against a server that asks for a login. Returns AFT's log lines.
fn push_log(run: impl FnOnce(&mut Fixture)) -> Vec<String> {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    crate::logging::capture_log_lines(|| {
        let mut f = runtime.block_on(Fixture::new("git", true, false, true, 0, "once"));
        f.client.connect(true);
        run(&mut f);
        assert_eq!(f.card_count(), 1);
    })
    .1
}

fn assert_push_log(lines: &[String], reason: &str, code: &str) {
    let expected = format!(
        "INFO approval card gave nothing: reason={reason} code={code} kind=git request_id=git-card-1 task_id=bash-git"
    );
    let cards = lines
        .iter()
        .filter(|line| line.contains("approval card gave nothing"))
        .collect::<Vec<_>>();
    assert_eq!(cards, [&expected]);
    for line in lines {
        for secret in [
            std::str::from_utf8(K1).unwrap(),
            "YWxpY2U6",
            "invented",
            "alice",
            "org/repo",
        ] {
            assert!(!line.contains(secret), "{line}");
        }
    }
}

#[test]
fn git_card_log_is_silent_after_the_credential_was_sent() {
    let lines = push_log(|f| assert_eq!(f.request("GET", PUSH)["status"], 200));
    assert!(
        !lines.iter().any(|line| line.contains("approval card")),
        "{lines:?}"
    );
}

#[test]
fn git_card_log_names_a_credential_that_cannot_be_hidden() {
    let lines = push_log(|f| {
        // Longer than any value that the proxy can hide in a reply.
        *f.helper.password.lock().unwrap() = b"invented".repeat(64 * 1024);
        assert_eq!(f.request("GET", PUSH)["status"], 401);
    });
    assert_push_log(&lines, "not_maskable", "secret_not_maskable");
}

#[test]
fn git_card_log_names_a_server_that_went_away_after_the_approval() {
    let lines = push_log(|f| {
        let closed = std::net::TcpListener::bind(("127.0.0.1", 0))
            .unwrap()
            .local_addr()
            .unwrap();
        let (approved, was_approved) = std::sync::mpsc::channel();
        let (moved, was_moved) = std::sync::mpsc::channel();
        *f.helper.before_fill.lock().unwrap() = Some(Box::new(move || {
            approved.send(()).unwrap();
            was_moved.recv().unwrap();
        }));
        let Fixture { client, proxy, .. } = f;
        std::thread::scope(|scope| {
            let push = scope.spawn(|| {
                client.command(
                    json!({"op":"request","method":"GET","path":PUSH,"headers":{},"body":""}),
                )
            });
            was_approved.recv().unwrap();
            proxy.test_upstream("localhost", closed);
            moved.send(()).unwrap();
            push.join().unwrap();
        });
        assert_eq!(
            proxy.approval_status(),
            ["The server could not be reached after the approval, so nothing was sent; run the command again."]
        );
    });
    assert_push_log(&lines, "upstream_unreachable", "git_server_unreachable");
}

#[cfg(target_os = "linux")]
#[path = "git_vm_proof.rs"]
mod git_vm_proof;
