//! Real proxy requests against a vault that files its approval cards itself.

use super::unfilled::{line, Cause};
use super::vault_tests::{condition, live_config, record, Clock, PhoneGuard};
use super::*;
use crate::secret::transport::fake::FakeClaustrum;

const CARD: &str = "01HF7YAT000000000000000009";
const WAITING: &str =
    "secret test: waiting for your approval for localhost (requests wait up to 10 minutes)";

fn open_card() -> Value {
    json!({"status":"approval_required", "request_id":CARD,
        "expires_at_ms":crate::secret::now_ms() + 600_000})
}

fn refusal(code: &str, class: &str, reason: Option<&str>) -> Value {
    let mut error = json!({"code":code, "class":class});
    if let Some(reason) = reason {
        error["reason"] = json!(reason);
    }
    json!({"result":{"error":error}})
}

struct Wait {
    daemon: FakeClaustrum,
    phone: PhoneGuard,
    server: Server,
    proxy: SecretProxy,
    clock: Arc<Clock>,
    worker: std::thread::JoinHandle<Value>,
}

/// Start one request whose key waits for a card the vault filed.
async fn waiting(second_key: bool) -> Wait {
    let daemon = FakeClaustrum::start();
    let mut second = record("header:x-second");
    second.name = "second".into();
    {
        let mut state = daemon.state.lock().unwrap();
        state.records = vec![record("authorization_bearer"), second];
        state.filed_card = Some(open_card());
    }
    let phone = PhoneGuard::install();
    let server = Server::new("echo-request").await;
    let clock = Clock::new();
    let mut cfg = live_config(&daemon, server.address.port(), clock.clone());
    let mut headers = json!({"authorization":format!("Bearer {MARKER}")});
    if second_key {
        cfg.scanned_labels.push("second".into());
        headers["x-second"] = json!("{{ck-secret:second}}");
    }
    let proxy = SecretProxy::start_with_tls(cfg, server.client_tls.clone()).unwrap();
    let mut client = Client::spawn(&proxy, &server);
    proxy.arm_command(client.process.id()).unwrap();
    client.connect(false);
    let worker = std::thread::spawn(move || client.request("/approved", headers, ""));
    let waits = if second_key { 2 } else { 1 };
    condition(|| proxy.approval_status().len() == waits).await;
    assert!(
        server.seen.lock().is_empty(),
        "nothing is sent while waiting"
    );
    Wait {
        daemon,
        phone,
        server,
        proxy,
        clock,
        worker,
    }
}

impl Wait {
    fn refused(self, body: &str) -> String {
        let reply = self.worker.join().unwrap();
        assert_eq!(reply["status"], 403, "{reply}");
        assert_eq!(
            reply["body"],
            format!("AFT's secret proxy refused the request: test (localhost). {body}")
        );
        assert!(self.server.seen.lock().is_empty());
        assert!(self.proxy.approval_status().is_empty());
        assert!(
            self.phone.phone.state.lock().unwrap().requests.is_empty(),
            "AFT must not file a card for the vault's own"
        );
        let lines = self.proxy.state.test_refusals.lock();
        assert_eq!(lines.len(), 1, "{lines:?}");
        lines[0].clone()
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_request_goes_out_once_after_the_person_allows_the_vaults_card() {
    let wait = waiting(false).await;
    assert_eq!(wait.proxy.approval_status(), [WAITING]);
    wait.daemon.state.lock().unwrap().allow_filed("test");
    let reply = wait.worker.join().unwrap();
    assert_eq!(reply["status"], 200, "{reply}");
    let seen = wait.server.seen.lock();
    assert_eq!(seen.len(), 1);
    assert_eq!(
        seen[0]["headers"]["authorization"],
        format!("Bearer {}", std::str::from_utf8(K1).unwrap())
    );
    assert!(wait.proxy.approval_status().is_empty());
    assert!(wait.phone.phone.state.lock().unwrap().requests.is_empty());
    let state = wait.daemon.state.lock().unwrap();
    assert_eq!(state.calls, 2);
    assert_eq!(state.params[0], state.params[1], "the same ask is repeated");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_no_to_the_vaults_card_reads_like_every_no_and_the_log_names_the_vault() {
    let wait = waiting(false).await;
    wait.daemon.state.lock().unwrap().request_error =
        Some(refusal("pending_limit", "transient", Some("declined")));
    let line = wait.refused("The approval was declined.");
    assert!(line.contains("reason=approval_declined"), "{line}");
    assert!(line.contains(&format!("request_id={CARD:?}")), "{line}");
    assert!(line.contains("filed_by=vault outcome=declined"), "{line}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_requests_own_deadline_ends_a_wait_for_the_vaults_card() {
    let wait = waiting(false).await;
    wait.clock.advance(600_000);
    let line = wait.refused("The approval hasn't been answered yet.");
    assert!(
        line.contains("reason=approval_pending_at_deadline"),
        "{line}"
    );
    assert!(line.contains("filed_by=vault"), "{line}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_request_with_two_keys_goes_out_only_when_both_are_released() {
    let wait = waiting(true).await;
    wait.daemon.state.lock().unwrap().allow_filed("second");
    condition(|| wait.proxy.approval_status().len() == 1).await;
    assert_eq!(wait.proxy.approval_status(), [WAITING]);
    assert!(wait.server.seen.lock().is_empty());
    wait.daemon.state.lock().unwrap().allow_filed("test");
    let reply = wait.worker.join().unwrap();
    assert_eq!(reply["status"], 200, "{reply}");
    assert_eq!(wait.server.seen.lock().len(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stopping_the_command_ends_a_wait_for_the_vaults_card() {
    let mut wait = waiting(false).await;
    wait.proxy.stop();
    assert_eq!(
        wait.proxy.saved_key_lines(),
        [line(
            "test",
            "localhost",
            Cause::Open { notice: false },
            false
        )],
        "AFT can't promise a notice about the vault's own card"
    );
    let calls = wait.daemon.state.lock().unwrap().calls;
    // Longer than the pause between two asks.
    tokio::time::sleep(Duration::from_secs(3)).await;
    assert_eq!(wait.daemon.state.lock().unwrap().calls, calls);
    assert!(wait.server.seen.lock().is_empty());
}

/// The person's yes belongs to the chat and the key, not to one command. AFT
/// has no call that ends the vault's card, so the card outlives the command.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_yes_after_the_command_stopped_counts_for_the_chats_next_command() {
    let mut wait = waiting(false).await;
    wait.proxy.stop();
    let asked = wait.daemon.state.lock().unwrap().calls;
    wait.daemon.state.lock().unwrap().allow_filed("test");

    let mut cfg = live_config(&wait.daemon, wait.server.address.port(), Clock::new());
    cfg.authorization_scope = wait.proxy.state.config.authorization_scope.clone();
    let proxy = SecretProxy::start_with_tls(cfg, wait.server.client_tls.clone()).unwrap();
    let mut client = Client::spawn(&proxy, &wait.server);
    proxy.arm_command(client.process.id()).unwrap();
    client.connect(false);
    let reply = client.request("/approved", ports_tests::bearer(), "");
    assert_eq!(reply["status"], 200, "{reply}");
    assert_eq!(wait.server.seen.lock().len(), 1);
    assert_eq!(
        wait.daemon.state.lock().unwrap().calls,
        asked + 1,
        "the next command gets the key without a new wait"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_log_says_why_the_vault_released_nothing() {
    const PRIVATE: &str = "sk-Private-Text";
    for (answer, code) in [
        (
            refusal("secret_setup_incomplete", "permanent", None),
            "secret_setup_incomplete",
        ),
        (refusal("later_code", "permanent", None), "later_code"),
        (refusal(PRIVATE, "permanent", None), "unlisted"),
        (json!({"result":{"status":PRIVATE}}), "unreadable_reply"),
        (json!({"code":"internal","message":PRIVATE}), "transport"),
    ] {
        let daemon = FakeClaustrum::start();
        {
            let mut state = daemon.state.lock().unwrap();
            state.record = Some(record("authorization_bearer"));
            state.request_error = Some(answer);
        }
        let _phone = PhoneGuard::install();
        let server = Server::new("echo-request").await;
        let proxy = SecretProxy::start_with_tls(
            live_config(&daemon, server.address.port(), Clock::new()),
            server.client_tls.clone(),
        )
        .unwrap();
        let mut client = Client::spawn(&proxy, &server);
        proxy.arm_command(client.process.id()).unwrap();
        client.connect(false);
        let reply = client.request(
            "/approved",
            json!({"authorization":format!("Bearer {MARKER}")}),
            "",
        );
        assert_eq!(reply["status"], 403, "{reply}");
        assert_eq!(
            reply["body"],
            "AFT's secret proxy refused the request: test (localhost). The vault did not release the secret."
        );
        let lines = proxy.state.test_refusals.lock();
        assert_eq!(
            *lines,
            [format!(
                "secret proxy refused reason=vault_unavailable label=\"test\" host=\"localhost\" code={code}"
            )]
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn too_many_open_questions_get_a_line_of_their_own() {
    let daemon = FakeClaustrum::start();
    {
        let mut state = daemon.state.lock().unwrap();
        state.record = Some(record("authorization_bearer"));
        state.request_error = Some(refusal("pending_limit", "transient", None));
    }
    let _phone = PhoneGuard::install();
    let server = Server::new("echo-request").await;
    let proxy = SecretProxy::start_with_tls(
        live_config(&daemon, server.address.port(), Clock::new()),
        server.client_tls.clone(),
    )
    .unwrap();
    let mut client = Client::spawn(&proxy, &server);
    proxy.arm_command(client.process.id()).unwrap();
    client.connect(false);
    let reply = client.request("/approved", ports_tests::bearer(), "");
    assert_eq!(reply["status"], 403, "{reply}");
    assert_eq!(
        reply["body"],
        "AFT's secret proxy refused the request: test (localhost). Too many questions about saved keys and logins are still open."
    );
    assert_eq!(
        proxy.saved_key_lines(),
        ["The saved key `test` wasn't filled in for localhost: too many questions about saved keys and logins are still open. The request wasn't sent. Ask the person to answer or decline them, then try again."]
    );
}
