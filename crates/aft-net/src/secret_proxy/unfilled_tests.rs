//! What the agent and the log learn about a saved key that wasn't filled in.

use super::super::unfilled::{line, Cause, SHOWN};
use super::vault_tests::{condition, live_config, record, Clock, PhoneGuard};
use super::*;
use crate::secret::transport::fake::FakeClaustrum;
use crate::secret::NotFoundReason;

const REFUSED: &str = "The saved key `test` wasn't filled in for localhost: the vault has no key with this name that you may use there. The request wasn't sent. Ask the person to check the name and the sites the key is allowed for.";
const SENT: &str = "The saved key `test` wasn't filled in for localhost: the vault has no key with this name that you may use there. The request went out with the key's name as plain text.";
const NOTE: &str = r#"{"note":"{{ck-secret:test}}"}"#;

fn start(server: &Server, vault: Arc<Vault>, labels: &[&str]) -> (SecretProxy, Client) {
    let locations: Vec<_> = labels
        .iter()
        .map(|label| {
            let location = if *label == "test" {
                Location::Bearer
            } else {
                Location::Header(format!("x-{label}"))
            };
            (*label, location)
        })
        .collect();
    let proxy = SecretProxy::start_with_tls(
        config(vault, server.address.port(), &locations),
        server.client_tls.clone(),
    )
    .unwrap();
    let client = Client::spawn(&proxy, server);
    proxy.arm_command(client.process.id()).unwrap();
    (proxy, client)
}

fn log(proxy: &SecretProxy) -> Vec<String> {
    proxy.state.test_refusals.lock().clone()
}

fn bearer() -> Value {
    json!({"authorization":format!("Bearer {MARKER}")})
}

fn json_body() -> Value {
    json!({"content-type":"application/json"})
}

#[test]
fn the_lines_are_the_approved_texts() {
    assert_eq!(
        line("test", "localhost", Cause::NoKey(None), false),
        REFUSED
    );
    assert_eq!(line("test", "localhost", Cause::NoKey(None), true), SENT);
    assert_eq!(
        line("test", "example.com", Cause::Port(8443), false),
        "The saved key `test` wasn't filled in for example.com:8443: the key isn't allowed for this port. The request wasn't sent. Ask the person to save the key for this port too, under another name."
    );
    assert_eq!(
        line("test", "example.com", Cause::Port(8443), true),
        "The saved key `test` wasn't filled in for example.com:8443: the key isn't allowed for this port. The request went out with the key's name as plain text."
    );
    assert_eq!(
        line("test", "example.com", Cause::PlainHttp(80), false),
        "The saved key `test` wasn't filled in for example.com:80: AFT fills keys in only over HTTPS. The request wasn't sent."
    );
    let start = "The saved key `test` wasn't filled in for example.com:";
    for (cause, rest) in [
        (Cause::Open { notice: true }, "the person hasn't answered the card yet. The request wasn't sent. You get a notice when they answer. If they allow it, run the command again."),
        (Cause::Open { notice: false }, "the person hasn't answered the card yet. The request wasn't sent. Once they allow it, run the command again."),
        (Cause::Declined, "the person declined. The request wasn't sent. They can be asked again a minute after their answer."),
        (Cause::Expired, "nobody answered the card in time. The request wasn't sent."),
    ] {
        assert_eq!(
            line("test", "example.com", cause, false),
            format!("{start} {rest}")
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_name_in_a_header_or_the_target_refuses_the_request() {
    let encoded = "/outside?key=%7B%7Bck-secret%3Atest%7D%7D".to_owned();
    for (path, headers, body) in [
        ("/outside".to_owned(), bearer(), ""),
        (format!("/outside?key={MARKER}"), json!({}), ""),
        (encoded, json!({}), ""),
        // In a header and in the body: the header decides.
        (
            "/outside".to_owned(),
            json!({"authorization":format!("Bearer {MARKER}"),"content-type":"application/json"}),
            NOTE,
        ),
    ] {
        for h2 in [false, true] {
            let server = Server::new("echo-request").await;
            let vault = Vault::new();
            let (proxy, mut client) = start(&server, vault.clone(), &["test"]);
            for _ in 0..2 {
                client.connect(h2);
                let reply = client.request(&path, headers.clone(), body);
                assert_eq!(reply["status"], 403, "{path} {headers}: {reply}");
                assert_eq!(
                    reply["body"],
                    "AFT's secret proxy refused the request: test (localhost). The vault has no key with this name that you may use there."
                );
            }
            assert!(server.seen.lock().is_empty(), "{path} {headers} was sent");
            assert_eq!(proxy.saved_key_lines(), [REFUSED], "one line for two tries");
            assert_eq!(
                log(&proxy),
                [
                    r#"secret proxy refused reason=key_not_filled label="test" host="localhost" sent=false"#
                ]
            );
            let decisions: Vec<_> = vault.audits.lock().iter().map(|r| r.decision).collect();
            assert_eq!(decisions, [secret_rules::audit::Decision::Refused; 2]);
        }
    }
}

/// The vault's reason, the sentence for it, and the ending of a refused request.
const REASONS: [(NotFoundReason, &str, &str); 4] = [
    (
        NotFoundReason::UnknownName,
        "the vault has no key with this name for you.",
        "The request wasn't sent. Ask the person to check the name.",
    ),
    (
        NotFoundReason::OtherDestination,
        "the key isn't allowed for this site.",
        "The request wasn't sent. Ask the person to save the key for this site too, under another name.",
    ),
    (
        NotFoundReason::NoFonso,
        "this command belongs to no Fonso, so nobody can be asked.",
        "The request wasn't sent.",
    ),
    (
        NotFoundReason::ComputerRemoved,
        "This computer isn't in the person's CortexKit account any more, so saved keys given for all their computers can't be used here.",
        "The request wasn't sent.",
    ),
];

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_vaults_reason_reaches_the_line_the_answer_and_the_log() {
    let start_of_line = "The saved key `test` wasn't filled in for localhost:";
    for (reason, why, ending) in REASONS {
        let server = Server::new("echo-request").await;
        let vault = Vault::new();
        *vault.not_found.lock() = Some(reason);
        let (proxy, mut client) = start(&server, vault, &["test"]);
        client.connect(false);
        let code = reason.code();
        assert_eq!(client.request("/outside", json_body(), NOTE)["status"], 200);
        assert_eq!(
            proxy.saved_key_lines(),
            [format!(
                "{start_of_line} {why} The request went out with the key's name as plain text."
            )]
        );
        let reply = client.request("/outside", bearer(), "");
        assert_eq!(reply["status"], 403);
        let body = reply["body"].as_str().unwrap();
        assert!(
            body.to_lowercase().ends_with(&why.to_lowercase()),
            "{code}: {body}"
        );
        assert_eq!(
            proxy.saved_key_lines(),
            [format!("{start_of_line} {why} {ending}")]
        );
        assert_eq!(
            log(&proxy),
            [
                format!(
                    r#"secret proxy passed on reason=key_not_filled label="test" host="localhost" vault_reason={code} sent=true"#
                ),
                format!(
                    r#"secret proxy refused reason=key_not_filled label="test" host="localhost" vault_reason={code} sent=false"#
                ),
            ]
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_reason_that_changes_between_two_tries_keeps_one_line() {
    let server = Server::new("echo-request").await;
    let vault = Vault::new();
    let (proxy, mut client) = start(&server, vault.clone(), &["test"]);
    client.connect(false);
    for reason in [
        NotFoundReason::UnknownName,
        NotFoundReason::OtherDestination,
    ] {
        *vault.not_found.lock() = Some(reason);
        assert_eq!(client.request("/outside", bearer(), "")["status"], 403);
        assert_eq!(
            proxy.saved_key_lines(),
            [line("test", "localhost", Cause::NoKey(Some(reason)), false)]
        );
    }
    assert_eq!(log(&proxy).len(), 2);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_name_only_in_the_body_goes_out_with_a_line() {
    let server = Server::new("echo-request").await;
    let vault = Vault::new();
    let (proxy, mut client) = start(&server, vault.clone(), &["test"]);
    client.connect(false);
    for _ in 0..2 {
        assert_eq!(client.request("/outside", json_body(), NOTE)["status"], 200);
    }
    assert_eq!(server.seen.lock().len(), 2);
    assert_eq!(server.seen.lock()[0]["body"], NOTE);
    assert_eq!(proxy.saved_key_lines(), [SENT]);
    assert_eq!(
        log(&proxy),
        [r#"secret proxy passed on reason=key_not_filled label="test" host="localhost" sent=true"#]
    );
    let decisions: Vec<_> = vault.audits.lock().iter().map(|r| r.decision).collect();
    assert_eq!(decisions, [secret_rules::audit::Decision::Literal; 2]);
    // After one request that was sent and one that was refused, the one line
    // for this key and site tells about the refused request.
    assert_eq!(client.request("/outside", bearer(), "")["status"], 403);
    assert_eq!(proxy.saved_key_lines(), [REFUSED]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn one_unfilled_name_refuses_and_the_lines_name_each() {
    let second = REFUSED.replace("`test`", "`second`");
    // Both unknown, one of them only in the body.
    let server = Server::new("echo-request").await;
    let (proxy, mut client) = start(&server, Vault::new(), &["test", "second"]);
    client.connect(false);
    let mut headers = json_body();
    headers["x-second"] = json!("{{ck-secret:second}}");
    assert_eq!(client.request("/outside", headers, NOTE)["status"], 403);
    assert!(server.seen.lock().is_empty());
    assert_eq!(proxy.saved_key_lines(), [REFUSED, second.as_str()]);
    assert_eq!(log(&proxy).len(), 2);
    // One filled in, one unknown: only the unknown one is named.
    let vault = Vault::new();
    let (proxy, mut client) = start(&server, vault.clone(), &["test", "second"]);
    vault.rules.lock().remove("second");
    client.connect(false);
    let mut headers = bearer();
    headers["x-second"] = json!("{{ck-secret:second}}");
    let reply = client.request("/approved", headers, "");
    assert_eq!(reply["status"], 403);
    assert!(reply["body"]
        .as_str()
        .unwrap()
        .contains(": second (localhost)."));
    assert!(server.seen.lock().is_empty());
    assert_eq!(proxy.saved_key_lines(), [second]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_body_name_gets_no_line_when_the_request_never_reached_the_site() {
    // Another key of the request refuses it.
    let server = Server::new("echo-request").await;
    let vault = Vault::new();
    let (proxy, mut client) = start(&server, vault.clone(), &["test", "second"]);
    vault.rules.lock().remove("test");
    *vault.refused_label.lock() = Some("second".into());
    client.connect(false);
    let mut headers = json_body();
    headers["x-second"] = json!("{{ck-secret:second}}");
    assert_eq!(client.request("/approved", headers, NOTE)["status"], 403);
    assert!(server.seen.lock().is_empty());
    assert!(proxy.saved_key_lines().is_empty());
    assert!(log(&proxy)
        .iter()
        .all(|line| line.contains("reason=vault_unavailable")));
    // The site closes the connection without an answer.
    let silent: TestUpstream = Arc::new(
        |_| -> std::pin::Pin<Box<dyn std::future::Future<Output = Response<Body>> + Send>> {
            panic!("this site never answers")
        },
    );
    let server = Server::with_upstream("plain", Some(silent)).await;
    let (proxy, mut client) = start(&server, Vault::new(), &["test"]);
    client.connect(false);
    assert_eq!(client.request("/outside", json_body(), NOTE)["status"], 403);
    assert!(proxy.saved_key_lines().is_empty());
    assert!(log(&proxy)
        .iter()
        .all(|line| line.contains("reason=upstream_send")));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_later_try_that_gets_the_key_removes_the_line() {
    let server = Server::new("echo-request").await;
    let (proxy, mut client) = start(&server, Vault::new(), &["test", "second"]);
    client.connect(false);
    let mut both = bearer();
    both["x-second"] = json!("{{ck-secret:second}}");
    assert_eq!(client.request("/outside", both, "")["status"], 403);
    assert_eq!(proxy.saved_key_lines().len(), 2);
    assert_eq!(client.request("/approved", bearer(), "")["status"], 200);
    assert_eq!(
        proxy.saved_key_lines(),
        [REFUSED.replace("`test`", "`second`")],
        "only the key that is still missing stays named"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_refusal_does_not_wait_for_a_person_who_was_asked_about_another_key() {
    // The vault is asked about the two keys in either order. If it refuses the
    // second one first, nobody is asked about the first any more.
    for _ in 0..40 {
        if refused_beside_a_key_a_person_is_asked_about().await {
            return;
        }
    }
    panic!("the person was never asked");
}

/// One request with a key that a person has to allow and one that the vault
/// refuses. Returns whether the person was asked.
async fn refused_beside_a_key_a_person_is_asked_about() -> bool {
    let daemon = FakeClaustrum::start();
    daemon.state.lock().unwrap().record = Some(record("authorization_bearer"));
    let guard = PhoneGuard::install();
    let server = Server::new("echo-request").await;
    let mut cfg = live_config(&daemon, server.address.port(), Clock::new());
    cfg.scanned_labels.push("second".into());
    let proxy = SecretProxy::start_with_tls(cfg, server.client_tls.clone()).unwrap();
    let mut client = Client::spawn(&proxy, &server);
    proxy.arm_command(client.process.id()).unwrap();
    client.connect(false);
    let mut headers = bearer();
    headers["x-second"] = json!("{{ck-secret:second}}");
    // Nobody answers the approval card, which would hold the request for ten
    // minutes. The client gives up after ten seconds.
    let reply = client.request("/approved", headers, "");
    assert_eq!(reply["status"], 403, "{reply}");
    assert!(server.seen.lock().is_empty());
    let mut lines = proxy.saved_key_lines();
    let refused = lines.pop();
    assert_eq!(refused, Some(REFUSED.replace("`test`", "`second`")));
    let asked = !lines.is_empty();
    if asked {
        // The card about the first key stays open, so the agent learns of it too.
        assert_eq!(
            lines,
            [line(
                "test",
                "localhost",
                Cause::Open { notice: false },
                false
            )]
        );
        guard.phone.card(1).await;
    }
    condition(|| proxy.approval_status().is_empty()).await;
    assert_eq!(
        !guard.phone.state.lock().unwrap().requests.is_empty(),
        asked
    );
    asked
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_new_reason_replaces_the_persons_no_and_a_released_key_ends_it() {
    let server = Server::new("echo-request").await;
    let vault = Vault::new();
    let (proxy, mut client) = start(&server, vault.clone(), &["test"]);
    let declined = || {
        proxy.state.approval_refused(
            "test",
            "localhost",
            super::super::diagnostics::Reason::ApprovalDeclined,
        );
        assert_eq!(
            proxy.saved_key_lines(),
            [line("test", "localhost", Cause::Declined, false)]
        );
    };
    client.connect(false);
    declined();
    // The name stands only in the body now, so this request goes out.
    assert_eq!(client.request("/outside", json_body(), NOTE)["status"], 200);
    assert_eq!(proxy.saved_key_lines(), [SENT]);
    declined();
    // The key is released, but the site doesn't take the request.
    let silent: TestUpstream = Arc::new(
        |_| -> std::pin::Pin<Box<dyn std::future::Future<Output = Response<Body>> + Send>> {
            panic!("this site never answers")
        },
    );
    let broken = Server::with_upstream("plain", Some(silent)).await;
    let (proxy, mut client) = start(&broken, Vault::new(), &["test"]);
    proxy.state.approval_refused(
        "test",
        "localhost",
        super::super::diagnostics::Reason::ApprovalDeclined,
    );
    client.connect(false);
    assert_eq!(client.request("/approved", bearer(), "")["status"], 403);
    assert!(proxy.saved_key_lines().is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_websocket_upgrade_refuses_like_any_request() {
    let server = Server::new("ws").await;
    let (proxy, mut client) = start(&server, Vault::new(), &["test"]);
    client.connect(false);
    let reply = client.request(
        "/outside",
        json!({"authorization":format!("Bearer {MARKER}"),"connection":"upgrade","upgrade":"websocket"}),
        "",
    );
    assert_eq!(reply["status"], 403, "{reply}");
    assert!(server.seen.lock().is_empty());
    assert_eq!(proxy.saved_key_lines(), [REFUSED]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_tunnel_that_carried_bytes_is_named_once_for_keys_that_were_filled_in_nowhere() {
    let https = Server::new("echo-request").await;
    let other = Server::new("echo-request").await;
    let (proxy, mut client) = start(&https, Vault::new(), &["test", "second"]);
    let port = other.address.port();
    // The client trusts only the first site, so its hello is all it sends.
    for _ in 0..2 {
        client.command(json!({"op":"connect","authority":format!("localhost:{port}")}));
    }
    let end = "AFT can't see this connection: if the request named";
    assert_eq!(
        proxy.saved_key_lines(),
        [format!("The saved keys `test` and `second` can't be filled in for localhost:{port}: the keys aren't allowed for this port. {end} one of the keys, it went out with the key's name as plain text.")]
    );
    assert_eq!(
        log(&proxy),
        [format!(
            r#"secret proxy passed on reason=port_not_allowed label="test,second" host="localhost" port={port} sent=unknown"#
        )]
    );
    client.connect(false);
    assert_eq!(client.request("/approved", bearer(), "")["status"], 200);
    assert_eq!(
        proxy.saved_key_lines(),
        [format!("The saved key `second` can't be filled in for localhost:{port}: the key isn't allowed for this port. {end} the key, it went out with the key's name as plain text.")]
    );
    let headers = json!({"x-second":"{{ck-secret:second}}"});
    assert_eq!(client.request("/approved", headers, "")["status"], 200);
    assert!(proxy.saved_key_lines().is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_tunnel_without_bytes_gets_no_line() {
    let server = Server::new("plain").await;
    let mut cfg = config(
        Vault::new(),
        server.address.port(),
        &[("test", Location::Bearer)],
    );
    cfg.test_https_port = None;
    let proxy = SecretProxy::start_with_tls(cfg, server.client_tls.clone()).unwrap();
    let mut client = Client::spawn(&proxy, &server);
    proxy.arm_command(client.process.id()).unwrap();
    assert_eq!(
        client.command(json!({"op":"cap_connections"}))["accepted"],
        16
    );
    assert!(proxy.saved_key_lines().is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn plain_http_that_names_a_key_is_refused_with_the_https_reason() {
    let server = Server::new("plain").await;
    let vault = Vault::new();
    let (proxy, mut client) = start(&server, vault.clone(), &["test"]);
    let send = |client: &mut Client, target: &str, header: &str| {
        let wire = format!(
            "GET {target} HTTP/1.1\r\nHost: ignored\r\nConnection: close\r\nProxy-Authorization: Basic <login>\r\n{header}\r\n\r\n"
        );
        client.command(json!({"op":"plain","wire":wire}))["wire"]
            .as_str()
            .unwrap()
            .to_owned()
    };
    let authorization = format!("Authorization: Bearer {MARKER}");
    let reply = send(&mut client, "http://Example.com/api", &authorization);
    assert!(reply.starts_with("HTTP/1.1 403"), "{reply}");
    assert!(reply.ends_with("AFT's secret proxy refused the request: test (example.com). AFT fills keys in only over HTTPS."), "{reply}");
    let target = format!("http://example.com:8080/api?key={MARKER}");
    assert!(send(&mut client, &target, "X-A: b").starts_with("HTTP/1.1 403"));
    // A request that names no key keeps the general refusal and gets no line.
    let reply = send(&mut client, "http://other.example/", "X-A: b");
    assert!(
        reply.ends_with("The command's proxy request is not supported."),
        "{reply}"
    );
    assert_eq!(
        proxy.saved_key_lines(),
        [
            line("test", "example.com", Cause::PlainHttp(80), false),
            line("test", "example.com", Cause::PlainHttp(8080), false),
        ]
    );
    assert_eq!(
        log(&proxy)[0],
        r#"secret proxy refused reason=https_only label="test" host="example.com" port=80 sent=false"#
    );
    assert_eq!(vault.calls.load(Ordering::SeqCst), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_missing_login_is_asked_for_and_a_wrong_one_is_refused() {
    let server = Server::new("plain").await;
    let vault = Vault::new();
    let (proxy, mut client) = start(&server, vault.clone(), &["test"]);
    let authority = format!("localhost:{}", server.address.port());
    let wrong = "Proxy-Authorization: Basic d3Jvbmc6\r\n";
    for target in [
        format!("CONNECT {authority}"),
        format!("GET http://{authority}/?key={MARKER}"),
    ] {
        let mut send = |login: &str| {
            let wire = format!("{target} HTTP/1.1\r\nHost: {authority}\r\n{login}\r\n");
            client.command(json!({"op":"plain","wire":wire}))["wire"]
                .as_str()
                .unwrap()
                .to_ascii_lowercase()
        };
        let asked = send("");
        let (head, body) = asked.split_once("\r\n\r\n").unwrap();
        assert!(head.starts_with("http/1.1 407"), "{asked}");
        let mut fields: Vec<_> = head
            .lines()
            .skip(1)
            .filter(|field| !field.starts_with("date:"))
            .collect();
        fields.sort_unstable();
        assert_eq!(
            fields,
            [
                "connection: close",
                "content-length: 0",
                r#"proxy-authenticate: basic realm="aft""#,
            ],
            "the answer tells nothing about the login or the command"
        );
        assert!(body.is_empty(), "{body}");
        assert!(proxy.saved_key_lines().is_empty());
        let close = format!("Connection: close\r\n{wrong}");
        assert!(send(&close).starts_with("http/1.1 403"));
    }
    assert!(server.seen.lock().is_empty());
    assert_eq!(vault.calls.load(Ordering::SeqCst), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn real_git_gets_its_key_and_is_refused_where_there_is_none() {
    let server = Server::new("echo-request").await;
    let (proxy, mut client) = start(&server, Vault::new(), &["test"]);
    let refused = client.command(json!({"op":"git","path":"/outside"}));
    assert!(
        refused["stderr"].as_str().unwrap().contains("403"),
        "{refused}"
    );
    assert!(server.seen.lock().is_empty());
    assert_eq!(proxy.saved_key_lines(), [REFUSED]);
    // The site isn't a real repository. What counts is Git's first request.
    let reply = client.command(json!({"op":"git","path":"/approved"}));
    let seen = server.seen.lock();
    let first = seen.first().unwrap_or_else(|| panic!("{reply}"));
    assert!(first["target"]
        .as_str()
        .unwrap()
        .contains("/approved/info/refs"));
    assert_eq!(
        first["headers"]["authorization"],
        "Bearer test-key-12345678"
    );
    assert!(first["headers"].get("proxy-authorization").is_none());
    drop(seen);
    assert!(proxy.saved_key_lines().is_empty());
}

#[test]
fn thousands_of_sites_keep_the_result_and_the_memory_small() {
    let proxy =
        SecretProxy::start(config(Vault::new(), 443, &[("test", Location::Bearer)])).unwrap();
    let site = |index: usize| format!("host-{index}.example");
    for index in 0..SHOWN + 5 {
        proxy
            .state
            .key_unfilled("test", &site(index), Cause::NoKey(None), false);
    }
    let lines = proxy.saved_key_lines();
    assert_eq!(lines.len(), SHOWN + 1);
    assert_eq!(lines[0], line("test", &site(0), Cause::NoKey(None), false));
    assert_eq!(lines[SHOWN], "AFT left out 5 more lines like these.");
    for index in 0..5000 {
        proxy
            .state
            .key_unfilled("test", &site(index), Cause::NoKey(None), false);
        proxy.state.tunnel_used(&site(index), 8443);
    }
    let lines = proxy.saved_key_lines();
    assert_eq!(lines.len(), SHOWN + 1);
    assert_eq!(
        lines[SHOWN],
        "AFT left out at least 246 more lines like these."
    );
    assert_eq!(proxy.state.unfilled.lock().remembered(), 256);
}

#[test]
fn a_name_or_site_that_spells_a_key_is_scrubbed_in_the_lines_and_the_log() {
    let mut proxy =
        SecretProxy::start(config(Vault::new(), 443, &[("test", Location::Bearer)])).unwrap();
    let key = std::str::from_utf8(K1).unwrap();
    let host = format!("{key}.example");
    proxy.state.install("test", K1).unwrap();
    let (_, logged) = aft_base::logging::capture_log_lines(|| {
        proxy
            .state
            .key_unfilled(key, &host, Cause::NoKey(None), false);
        proxy.state.tunnel_used(&host, 8443);
    });
    // The host in the next line is recorded first and installed as a key later.
    let later = std::str::from_utf8(K2).unwrap();
    proxy
        .state
        .key_unfilled("test", later, Cause::NoKey(None), true);
    proxy.state.install("test", K2).unwrap();
    assert_eq!(logged.len(), 2, "{logged:?}");
    assert!(logged.iter().all(|line| !line.contains(key)), "{logged:?}");
    let running = proxy.saved_key_lines();
    assert_eq!(running.len(), 3);
    proxy.stop();
    assert!(proxy.state.patterns.lock().is_empty());
    for lines in [running, proxy.saved_key_lines()] {
        assert_eq!(lines.len(), 3, "the lines outlive the command");
        assert!(
            lines
                .iter()
                .all(|line| !line.contains(key) && !line.contains(later)),
            "{lines:?}"
        );
    }
}
