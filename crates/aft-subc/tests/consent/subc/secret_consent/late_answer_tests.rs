//! A command ends before the person answers its card for a saved key: real
//! proxy requests, a vault stand-in, and an Approvals stand-in that replays
//! recorded replies.

use super::decode_filer_reply as decode_result;
use aft_net::secret::consent::{pending_scope_stamps, TEST_TRANSPORT_LOCK};
use aft_net::secret::transport::fake::FakeClaustrum;
use aft_net::secret_proxy::tests::vault_tests::{condition, live_config, record, Clock};
use aft_net::secret_proxy::tests::{Client, Server, MARKER};
use aft_net::secret_proxy::{ProxyConfig, SecretProxy};
use aft_subc::testing::consent::{
    presence::CapabilityFuture, ConsentCall, ConsentFuture, ConsentTransport,
};
use aft_subc::testing::secret_consent::SubcSecretConsent;
use serde_json::{json, Value};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const NOTICE: &str = "The saved key `test` wasn't filled in for localhost: the person hasn't answered the card yet. The request wasn't sent. You get a notice when they answer. If they allow it, run the command again.";
const NO_NOTICE: &str = "The saved key `test` wasn't filled in for localhost: the person hasn't answered the card yet. The request wasn't sent. Once they allow it, run the command again.";
const DECLINED: &str = "The saved key `test` wasn't filled in for localhost: the person declined. The request wasn't sent. They can be asked again a minute after their answer.";
const EXPIRED: &str = "The saved key `test` wasn't filled in for localhost: nobody answered the card in time. The request wasn't sent.";

const CASES: &str = include_str!("../../fixtures/vault-late-answers-v1.1/cases.json");

/// The recorded exchanges of one case.
fn case(name: &str) -> Value {
    serde_json::from_str::<Value>(CASES).unwrap()[name].clone()
}

#[test]
fn the_recorded_late_answers_are_the_bytes_that_approvals_published() {
    use sha2::{Digest, Sha256};
    let files = [
        (
            "README.md",
            include_str!("../../fixtures/vault-late-answers-v1.1/README.md"),
        ),
        ("cases.json", CASES),
    ];
    let sums: String = files
        .iter()
        .map(|(name, text)| format!("{:x}  {name}\n", Sha256::digest(text.as_bytes())))
        .collect();
    let published = include_str!("../../fixtures/vault-late-answers-v1.1/SHA256SUMS");
    assert_eq!(sums, published);
}

fn answered(name: &str) -> Value {
    macro_rules! recorded {
        ($name:literal) => {
            include_str!(concat!(
                "../../fixtures/desktop-answers-requester-v1/",
                $name,
                ".json"
            ))
        };
    }
    let text = match name {
        "allow" => recorded!("secret-use-api-key-allow"),
        "decline" => recorded!("secret-use-api-key-decline"),
        "expired" => recorded!("expired-secret-use-api-key"),
        _ => unreachable!(),
    };
    serde_json::from_str::<Value>(text).unwrap()["requester_await"]["reply"].clone()
}

/// How Approvals takes `consent.detach`.
enum Detach {
    /// An Approvals that doesn't list the capability.
    Unlisted,
    Recorded,
    Replies(Value),
    Silent,
}

struct Approvals {
    detach: Detach,
    calls: Mutex<Vec<ConsentCall>>,
    answer: tokio::sync::watch::Sender<Option<Value>>,
}

impl Approvals {
    fn count(&self, method: &str) -> usize {
        self.calls(method).len()
    }

    fn calls(&self, method: &str) -> Vec<ConsentCall> {
        let calls = self.calls.lock().unwrap();
        calls
            .iter()
            .filter(|call| call.method == method)
            .cloned()
            .collect()
    }
}

impl ConsentTransport for Approvals {
    fn tells_late_answers(&self, _: Duration) -> CapabilityFuture {
        let listed = !matches!(self.detach, Detach::Unlisted);
        Box::pin(async move { listed })
    }

    fn call(&self, call: ConsentCall) -> ConsentFuture {
        self.calls.lock().unwrap().push(call.clone());
        let recorded = case("filed_by_a_module");
        match call.method {
            "consent.request" => {
                let reply = decode_result(&recorded["file"]["reply"]);
                Box::pin(async move { reply })
            }
            "consent.await" => {
                let mut answer = self.answer.subscribe();
                let hold = Duration::from_millis(call.params["timeout_ms"].as_u64().unwrap());
                Box::pin(async move {
                    let answered = answer.wait_for(Option::is_some);
                    match tokio::time::timeout(hold, answered).await {
                        Ok(Ok(reply)) => decode_result(reply.as_ref().unwrap()),
                        _ => {
                            let mut open = decode_result(&recorded["detach"]["reply"])?;
                            open.as_object_mut().unwrap().remove("detached");
                            Ok(open)
                        }
                    }
                })
            }
            "consent.detach" => {
                assert_eq!(call.params, recorded["detach"]["params"]);
                let reply = match &self.detach {
                    Detach::Unlisted => panic!("this Approvals doesn't know the call"),
                    Detach::Recorded => decode_result(&recorded["detach"]["reply"]),
                    Detach::Replies(reply) => decode_result(reply),
                    Detach::Silent => return Box::pin(std::future::pending()),
                };
                Box::pin(async move { reply })
            }
            "consent.withdraw" => Box::pin(async { Ok(json!({})) }),
            method => panic!("unexpected call: {method}"),
        }
    }
}

struct Fixture {
    daemon: FakeClaustrum,
    approvals: Arc<Approvals>,
    server: Server,
    config: ProxyConfig,
    _lock: std::sync::MutexGuard<'static, ()>,
}

impl Drop for Fixture {
    fn drop(&mut self) {
        aft_net::secret::consent::install_transport(None);
    }
}

type Request = std::thread::JoinHandle<Value>;

impl Fixture {
    async fn new(detach: Detach) -> Self {
        let lock = TEST_TRANSPORT_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let approvals = Arc::new(Approvals {
            detach,
            calls: Default::default(),
            answer: tokio::sync::watch::channel(None).0,
        });
        aft_net::secret::consent::install_transport(Some(Arc::new(SubcSecretConsent {
            transport: approvals.clone(),
            runtime: tokio::runtime::Handle::current(),
            cards: Default::default(),
        })));
        let daemon = FakeClaustrum::start();
        daemon.state.lock().unwrap().record = Some(record("authorization_bearer"));
        let server = Server::new("echo-request").await;
        let config = live_config(&daemon, server.address.port(), Clock::new());
        Self {
            daemon,
            approvals,
            server,
            config,
            _lock: lock,
        }
    }

    /// Start a command of the same chat.
    fn command(&self) -> (SecretProxy, Client) {
        let mut config = live_config(&self.daemon, self.server.address.port(), Clock::new());
        config.authorization_scope = self.config.authorization_scope.clone();
        let proxy = SecretProxy::start_for_test(config, self.server.client_tls.clone()).unwrap();
        let mut client = Client::spawn(&proxy, &self.server);
        proxy.arm_command(client.process.id()).unwrap();
        client.connect(false);
        (proxy, client)
    }

    /// Start a command whose request waits for the person.
    async fn waiting(&self) -> (SecretProxy, Request) {
        let (proxy, mut client) = self.command();
        let request = std::thread::spawn(move || client.request("/approved", bearer(), ""));
        condition(|| !proxy.approval_status().is_empty()).await;
        condition(|| self.approvals.count("consent.await") == 1).await;
        (proxy, request)
    }

    fn allow(&self) {
        let statement = self.approvals.calls("consent.request")[0].params["secret_use"]["items"][0]
            ["statement_b64url"]
            .as_str()
            .unwrap()
            .to_owned();
        self.daemon.state.lock().unwrap().approve(&statement);
        self.answer("allow");
    }

    fn answer(&self, name: &str) {
        self.approvals.answer.send_replace(Some(answered(name)));
    }

    /// AFT ends the command, as it does at the command's time limit and for a stop.
    fn end(&self, mut proxy: SecretProxy, request: Request) -> Vec<String> {
        proxy.process_tree_ended();
        let _ = request.join();
        assert!(self.server.seen.lock().is_empty(), "nothing was sent");
        proxy.saved_key_lines()
    }
}

fn bearer() -> Value {
    json!({"authorization":format!("Bearer {MARKER}")})
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_command_that_ends_first_is_reported_once_and_its_line_promises_the_notice() {
    let f = Fixture::new(Detach::Recorded).await;
    let (proxy, request) = f.waiting().await;
    let log = proxy.test_upstream("unused.test", f.server.address);
    assert_eq!(f.end(proxy, request), [NOTICE]);

    let filed = &f.approvals.calls("consent.request")[0];
    let detached = f.approvals.calls("consent.detach");
    assert_eq!(detached.len(), 1);
    assert_eq!(detached[0].scope, filed.scope);
    assert_eq!(detached[0].project_root, filed.project_root);
    assert_eq!(detached[0].session, filed.session);
    assert_eq!(f.approvals.count("consent.withdraw"), 0);
    let id = &filed.params["secret_use"]["items"][0]["request_id"];
    assert_eq!(
        log.refusals(),
        [format!("secret proxy refused reason=approval_pending_at_deadline label=\"test\" host=\"localhost\" request_id={id} outcome=pending_at_deadline")]
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_client_that_was_killed_is_reported_the_same_way() {
    let f = Fixture::new(Detach::Recorded).await;
    let (proxy, mut client) = f.command();
    let pid = client.process.id() as libc::pid_t;
    let request = std::thread::spawn(move || client.request("/approved", bearer(), ""));
    condition(|| f.approvals.count("consent.await") == 1).await;
    assert_eq!(unsafe { libc::kill(pid, libc::SIGKILL) }, 0);
    condition(|| proxy.saved_key_lines() == [NOTICE]).await;
    assert_eq!(f.end(proxy, request), [NOTICE]);
    assert_eq!(f.approvals.count("consent.detach"), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_older_approvals_is_not_called_and_no_notice_is_promised() {
    let f = Fixture::new(Detach::Unlisted).await;
    let (proxy, request) = f.waiting().await;
    assert_eq!(f.end(proxy, request), [NO_NOTICE]);
    assert_eq!(f.approvals.count("consent.detach"), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn only_the_last_of_two_commands_with_one_card_reports_its_end() {
    let f = Fixture::new(Detach::Recorded).await;
    let (first, first_request) = f.waiting().await;
    let (second, second_request) = f.waiting().await;
    assert_eq!(f.end(first, first_request), [NO_NOTICE]);
    assert_eq!(f.approvals.count("consent.detach"), 0);
    assert_eq!(f.end(second, second_request), [NOTICE]);
    assert_eq!(f.approvals.count("consent.detach"), 1);
    assert_eq!(f.approvals.count("consent.request"), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_answer_in_the_same_moment_counts_like_one_that_was_waited_for() {
    for (answer, line) in [
        ("allow", NO_NOTICE),
        ("decline", DECLINED),
        ("expired", EXPIRED),
    ] {
        let f = Fixture::new(Detach::Replies(answered(answer))).await;
        let (proxy, request) = f.waiting().await;
        assert_eq!(f.end(proxy, request), [line], "{answer}");
        assert_eq!(f.approvals.count("consent.detach"), 1);
        assert_eq!(f.approvals.count("consent.withdraw"), 0);
        assert!(
            !pending_scope_stamps().contains(f.config.authorization_scope.stamp()),
            "{answer}: the card is settled"
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_failed_report_leaves_the_card_open_and_promises_no_notice() {
    let refused = case("without_a_chat")["detach"]["reply"].clone();
    for detach in [Detach::Replies(refused), Detach::Silent] {
        let f = Fixture::new(detach).await;
        let (proxy, request) = f.waiting().await;
        let started = Instant::now();
        assert_eq!(f.end(proxy, request), [NO_NOTICE]);
        assert!(
            started.elapsed() < Duration::from_secs(8),
            "a silent Approvals must not hold the command's result"
        );
        assert_eq!(f.approvals.count("consent.detach"), 1);
        assert_eq!(f.approvals.count("consent.withdraw"), 0);
        assert!(pending_scope_stamps().contains(f.config.authorization_scope.stamp()));
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_new_try_takes_the_report_back_and_its_success_leaves_no_line() {
    let f = Fixture::new(Detach::Recorded).await;
    let (first, first_request) = f.waiting().await;
    assert_eq!(f.end(first, first_request), [NOTICE]);

    // The next command gives up once and tries again, like `curl --retry`.
    let (mut proxy, mut client) = f.command();
    client.connect(true);
    let reply =
        client.command(json!({"op":"request", "headers":bearer(), "client_timeout_ms":2000}));
    assert_eq!(reply["client_timed_out"], true, "{reply}");
    condition(|| proxy.saved_key_lines() == [NOTICE]).await;
    let filings = f.approvals.calls("consent.request");
    assert_eq!(filings.len(), 2, "the same card is filed again");
    assert_eq!(filings[0].params, filings[1].params);
    assert_eq!(filings[0].session, filings[1].session);
    assert_eq!(f.approvals.count("consent.detach"), 2);

    client.connect(true);
    let request = std::thread::spawn(move || client.request("/approved", bearer(), ""));
    condition(|| f.approvals.count("consent.request") == 3).await;
    f.allow();
    let reply = request.join().unwrap();
    assert_eq!(reply["status"], 200, "{reply}");
    proxy.process_tree_ended();
    assert!(proxy.saved_key_lines().is_empty());
    assert_eq!(f.approvals.count("consent.detach"), 2);
    assert_eq!(f.approvals.count("consent.withdraw"), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_no_and_a_card_nobody_answered_get_their_lines() {
    for (answer, line, reply_text) in [
        ("decline", DECLINED, "The approval was declined."),
        ("expired", EXPIRED, "The approval request expired."),
    ] {
        let f = Fixture::new(Detach::Recorded).await;
        let (proxy, request) = f.waiting().await;
        f.answer(answer);
        let reply = request.join().unwrap();
        assert!(
            reply["body"].as_str().unwrap().ends_with(reply_text),
            "{reply}"
        );
        assert_eq!(proxy.saved_key_lines(), [line]);
        assert_eq!(f.approvals.count("consent.detach"), 0);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_card_that_aft_withdraws_at_its_end_was_answered_by_nobody() {
    let f = Fixture::new(Detach::Recorded).await;
    let (proxy, mut client) = f.command();
    f.daemon.state.lock().unwrap().pending_expires_at_ms = Some(aft_net::secret::now_ms() + 3000);
    let reply = client.request("/approved", bearer(), "");
    assert!(
        reply["body"]
            .as_str()
            .unwrap()
            .ends_with("The approval request expired."),
        "{reply}"
    );
    assert_eq!(proxy.saved_key_lines(), [EXPIRED]);
    assert_eq!(f.approvals.count("consent.withdraw"), 1);
}
