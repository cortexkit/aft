//! Where a placeholder may stand: nobody is asked about a key that no place in
//! the request could take, and a key that finds no place isn't sent.

use super::super::unfilled::Cause;
use super::vault_tests::{condition, live_config, record, Clock, PhoneGuard};
use super::*;
use crate::secret::transport::fake::FakeClaustrum;
use secret_rules::audit::Decision;

const NO_PLACE: &str = "AFT's secret proxy refused the request: test (localhost). The placeholder is not in a place where this secret may go.";
const NO_PLACE_LOG: &str =
    r#"secret proxy refused reason=location_mismatch label="test" host="localhost""#;
const NO_PLACE_LINE: &str = "The saved key `test` wasn't filled in for localhost: it isn't in a place where AFT fills keys in. The request wasn't sent. Put it alone after `Authorization: Bearer` or `token`, or make it the whole value of a header, a query parameter or a JSON string.";
const MENTION_LINE: &str = "The saved key `test` wasn't filled in for localhost: it stood inside longer text. The request went out with the key's name as plain text.";
const MENTION_LOG: &str =
    r#"secret proxy passed on reason=location_mismatch label="test" host="localhost" sent=true"#;

fn start(server: &Server, vault: Arc<Vault>) -> (SecretProxy, Client) {
    let cfg = config(vault, server.address.port(), &[("test", Location::Bearer)]);
    launch(server, cfg)
}

fn launch(server: &Server, cfg: ProxyConfig) -> (SecretProxy, Client) {
    let proxy = SecretProxy::start_with_tls(cfg, server.client_tls.clone()).unwrap();
    let client = Client::spawn(&proxy, server);
    proxy.arm_command(client.process.id()).unwrap();
    (proxy, client)
}

fn key() -> &'static str {
    std::str::from_utf8(K1).unwrap()
}

/// A vault that files its cards itself and names a key's location only with the
/// key, so AFT learns the location after the person has said yes.
fn vault_with_card(path: &str) -> FakeClaustrum {
    let daemon = FakeClaustrum::start();
    let mut record = record("authorization_bearer");
    record.path = path.into();
    let mut state = daemon.state.lock().unwrap();
    state.record = Some(record);
    state.filed_card = Some(json!({"status":"approval_required",
        "request_id":"01HF7YAT000000000000000009",
        "expires_at_ms":crate::secret::now_ms() + 600_000}));
    drop(state);
    daemon
}

/// `gh issue comment`, as gh 2.108 sends it. The comment talks about the key.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn githubs_gh_gets_its_key_behind_the_word_token() {
    let body = format!(
        r#"{{"query":"mutation CommentCreate($input:AddCommentInput!){{addComment(input:$input){{commentEdge{{node{{url}}}}}}}}","variables":{{"input":{{"body":"Run it with GH_TOKEN={MARKER}","subjectId":"I_1"}}}}}}"#
    );
    let headers = json!({
        "accept": "application/vnd.github.merge-info-preview+json, application/vnd.github.nebula-preview",
        "authorization": format!("token {MARKER}"),
        "content-type": "application/json; charset=utf-8",
        "graphql-features": "merge_queue",
        "time-zone": "Europe/Berlin",
        "user-agent": "GitHub CLI 2.108.0",
        "x-github-api-version": "2022-11-28",
    });
    for h2 in [false, true] {
        let daemon = vault_with_card("/graphql");
        let phone = PhoneGuard::install();
        let server = Server::new("echo-request").await;
        let cfg = live_config(&daemon, server.address.port(), Clock::new());
        let (proxy, mut client) = launch(&server, cfg);
        client.connect(h2);
        let (sent, text) = (headers.clone(), body.clone());
        let worker = std::thread::spawn(move || {
            let reply = client.request("/graphql", sent, &text);
            (reply, client)
        });
        condition(|| proxy.approval_status().len() == 1).await;
        assert!(server.seen.lock().is_empty());
        daemon.state.lock().unwrap().allow_filed("test");
        let (reply, mut client) = worker.join().unwrap();
        assert_eq!(reply["status"], 200, "h2={h2}: {reply}");
        assert!(!reply.to_string().contains(key()), "{reply}");
        let echoed = reply["body"].as_str().unwrap();
        assert!(echoed.ends_with(&format!("|token {MARKER}")), "{echoed}");
        assert_eq!(
            daemon.state.lock().unwrap().calls,
            2,
            "one question, repeated once after the card was answered"
        );
        // The person's yes also covers the next request.
        let again = client.request("/graphql", headers.clone(), &body);
        assert_eq!(again["status"], 200, "h2={h2}: {again}");
        assert_eq!(daemon.state.lock().unwrap().calls, 3);
        assert!(phone.phone.state.lock().unwrap().requests.is_empty());

        let seen = server.seen.lock();
        assert_eq!(seen.len(), 2);
        for request in seen.iter() {
            assert_eq!(
                request["headers"]["authorization"],
                format!("token {}", key())
            );
            assert_eq!(request["headers"]["user-agent"], "GitHub CLI 2.108.0");
            assert_eq!(request["body"], body, "the comment goes out as written");
        }
        assert!(proxy.state.test_refusals.lock().is_empty());
        assert_eq!(
            *proxy.state.test_fills.lock(),
            [r#"secret proxy filled in label="test" host="localhost""#],
            "one line for this command, key and site"
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_word_before_the_key_goes_out_as_the_program_wrote_it() {
    let server = Server::new("echo-request").await;
    let vault = Vault::new();
    let (_proxy, mut client) = start(&server, vault.clone());
    for h2 in [false, true] {
        client.connect(h2);
        for word in ["token", "Token", "tOKEN", "Bearer", "bearer"] {
            let headers = json!({"authorization":format!("{word} {MARKER}")});
            let reply = client.request("/approved", headers, "");
            assert_eq!(reply["status"], 200, "{word}: {reply}");
            let seen = server.seen.lock().pop().unwrap();
            assert_eq!(
                seen["headers"]["authorization"],
                format!("{word} {}", key())
            );
            let record = vault.audits.lock().pop().unwrap();
            assert_eq!(record.decision, Decision::Substituted);
            assert_eq!(record.location_kind.as_deref(), Some("bearer"));
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn nobody_is_asked_about_a_key_that_has_no_place_in_the_request() {
    let encoded = "%7B%7Bck-secret%3Atest%7D%7D";
    let mut cases: Vec<(String, Value, String)> = [
        format!("Basic {MARKER}"),
        format!("Digest {MARKER}"),
        format!("AWS4-HMAC-SHA256 {MARKER}"),
        format!("ApiKey {MARKER}"),
        format!("tokens {MARKER}"),
        format!("Bearer token {MARKER}"),
        format!(r#"Token token="{MARKER}""#),
        format!("Token token={MARKER}"),
        format!("token{MARKER}"),
        format!("token  {MARKER}"),
        format!("token\t{MARKER}"),
        format!("token {MARKER} x"),
        format!("token {MARKER}, token {MARKER}"),
        format!("token {MARKER},"),
        format!("Bearer  {MARKER}"),
    ]
    .map(|value| {
        (
            String::new(),
            json!({ "authorization": value }),
            String::new(),
        )
    })
    .into();
    cases.extend([
        // Only text about a key, but a server would get it in a header.
        (
            String::new(),
            json!({"x-note":format!("I would use {MARKER} here")}),
            String::new(),
        ),
        // A cookie never takes a key.
        (String::new(), json!({"cookie":MARKER}), String::new()),
        (format!("/{MARKER}"), json!({}), String::new()),
        (format!("?q=a{encoded}"), json!({}), String::new()),
        (
            format!("?key={encoded}&key={encoded}"),
            json!({}),
            String::new(),
        ),
        // The body only talks about the key. The header decides.
        (
            String::new(),
            json!({"authorization":format!("Basic {MARKER}"),"content-type":"application/json"}),
            format!(r#"{{"body":"use {MARKER} here"}}"#),
        ),
    ]);
    let server = Server::new("echo-request").await;
    let vault = Vault::new();
    let (proxy, mut client) = start(&server, vault.clone());
    let refused = |reply: &Value, case: &str| {
        assert_eq!(reply["status"], 403, "{case}: {reply}");
        assert_eq!(reply["body"], NO_PLACE, "{case}");
        let audits = std::mem::take(&mut *vault.audits.lock());
        assert_eq!(audits.len(), 1, "{case}");
        assert_eq!(audits[0].decision, Decision::Refused, "{case}");
    };
    // The vault has the key for the first site and doesn't know the second one:
    // nobody asks it, so the reason is the same.
    for site in ["/approved", "/outside"] {
        for h2 in [false, true] {
            client.connect(h2);
            for (rest, headers, body) in &cases {
                let path = format!("{site}{rest}");
                let reply = client.request(&path, headers.clone(), body);
                refused(&reply, &format!("h2={h2} {path} {headers}"));
            }
        }
    }
    let authority = format!("localhost:{}", server.address.port());
    for second in [format!("token {MARKER}"), "Basic b3RoZXI=".into()] {
        assert_eq!(
            client.command(json!({"op":"connect","raw":true}))["ok"],
            true
        );
        let wire = format!("GET /approved HTTP/1.1\r\nHost: {authority}\r\nAuthorization: token {MARKER}\r\nAuthorization: {second}\r\nConnection: close\r\n\r\n");
        let reply = client.command(json!({"op":"raw","wire":wire}));
        let wire = reply["wire"].as_str().unwrap();
        assert!(wire.starts_with("HTTP/1.1 403"), "{wire}");
        assert!(wire.contains(NO_PLACE), "{wire}");
        refused(&json!({"status":403,"body":NO_PLACE}), "two headers");
    }
    assert_eq!(
        *proxy.state.test_refusals.lock(),
        [format!("{NO_PLACE_LOG} sent=false")],
        "one line for this command, key and site"
    );
    assert_eq!(proxy.saved_key_lines(), [NO_PLACE_LINE]);
    assert_eq!(vault.calls.load(Ordering::SeqCst), 0);
    assert!(server.seen.lock().is_empty());
}

/// A comment that an agent posts can name a key. That must not stop the
/// request, and a person has nothing to decide about it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_body_that_only_talks_about_a_key_goes_out_without_a_question() {
    let server = Server::new("binary-request").await;
    let vault = Vault::new();
    let (proxy, mut client) = start(&server, vault.clone());
    let json_type = "application/json";
    let large = padded_json(
        2 * 1024 * 1024,
        // The text goes on after the part that AFT reads.
        &format!(r#"{{"body":"use {MARKER} here "#),
        r#""}"#,
    );
    for h2 in [false, true] {
        client.connect(h2);
        for (content_type, body, audited) in [
            (json_type, format!(r#"{{"{MARKER}":1}}"#), 1),
            (json_type, format!(r#"{{"body":"use {MARKER} here"}}"#), 1),
            (
                json_type,
                format!(r#"{{"body":"say \"{MARKER}\"","{MARKER}":1}}"#),
                1,
            ),
            (json_type, large.clone(), 1),
            // AFT never looks into these bodies.
            (
                "application/x-www-form-urlencoded",
                format!("key={MARKER}"),
                0,
            ),
            ("text/plain", MARKER.to_owned(), 0),
        ] {
            let reply = client.request("/approved", json!({"content-type":content_type}), &body);
            let start = &body[..body.len().min(80)];
            assert_eq!(reply["status"], 204, "h2={h2} {start}: {reply}");
            assert_eq!(vault.calls.load(Ordering::SeqCst), 0, "{start}");
            assert_received_body(&server.seen.lock().pop().unwrap(), &body);
            let audits = std::mem::take(&mut *vault.audits.lock());
            assert_eq!(audits.len(), audited, "{start}");
            assert!(audits
                .iter()
                .all(|record| record.decision == Decision::Literal));
        }
    }
    assert_eq!(*proxy.state.test_refusals.lock(), [MENTION_LOG]);
    assert_eq!(proxy.saved_key_lines(), [MENTION_LINE]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_line_about_longer_text_fits_the_request() {
    let long = format!(r#"{{"auth":"token {MARKER}"}}"#);
    let cut = padded_json(
        2 * 1024 * 1024,
        &format!(r#"{{"auth":"token {MARKER} "#),
        r#""}"#,
    );
    let name = format!(r#"{{"{MARKER}":1}}"#);
    let filled = json!({"authorization":format!("Bearer {MARKER}")});
    let json_body = json!({"content-type":"application/json"});
    for (requests, expected) in [
        (vec![(&json_body, long.as_str())], true),
        (vec![(&json_body, cut.as_str())], true),
        // A name on its own isn't inside a longer text.
        (vec![(&json_body, name.as_str())], false),
        (vec![(&filled, ""), (&json_body, long.as_str())], false),
        (vec![(&json_body, long.as_str()), (&filled, "")], false),
    ] {
        let server = Server::new("binary-request").await;
        let (proxy, mut client) = start(&server, Vault::new());
        client.connect(false);
        for (headers, body) in requests {
            let reply = client.request("/approved", headers.clone(), body);
            assert_eq!(reply["status"], 204, "{reply}");
        }
        let lines = proxy.saved_key_lines();
        assert_eq!(lines.is_empty(), !expected, "{lines:?}");
        assert!(lines.iter().all(|line| line == MENTION_LINE), "{lines:?}");
    }
}

#[test]
fn longer_text_is_named_for_the_first_site_only() {
    let proxy =
        SecretProxy::start(config(Vault::new(), 443, &[("test", Location::Bearer)])).unwrap();
    for host in ["localhost", "b.example", "localhost"] {
        proxy.state.key_mentioned("test", host);
    }
    assert_eq!(proxy.saved_key_lines(), [MENTION_LINE]);
    // A stopped request to the same site needs the person more.
    proxy
        .state
        .key_unfilled("test", "localhost", Cause::NoPlace, false);
    assert_eq!(proxy.saved_key_lines(), [NO_PLACE_LINE]);
    proxy.state.key_filled("test", "localhost");
    proxy.state.key_mentioned("test", "localhost");
    assert!(proxy.saved_key_lines().is_empty());
}

/// Each of these places could take some key, so the vault is asked. Its answer
/// then shows that this key belongs behind `Bearer` or `token`.
#[test]
fn an_approved_key_that_found_no_place_is_not_sent_and_not_logged() {
    let (_, logged) = aft_base::logging::capture_log_lines(|| {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .on_thread_start(aft_base::logging::capture_follower())
            .build()
            .unwrap()
            .block_on(async {
                for (path, headers, body) in [
                    ("/approved".to_owned(), json!({"x-api-key":MARKER}), ""),
                    (format!("/approved?key={MARKER}"), json!({}), ""),
                    (
                        "/approved".to_owned(),
                        json!({"content-type":"application/json"}),
                        r#"{"body":"{{ck-secret:test}}"}"#,
                    ),
                    ("/approved".to_owned(), json!({"authorization":MARKER}), ""),
                ] {
                    released_without_a_place(&path, headers, body).await;
                }
            });
    });
    let refusals: Vec<_> = logged
        .iter()
        .filter(|line| line.ends_with(NO_PLACE_LOG))
        .collect();
    assert_eq!(refusals.len(), 4, "{logged:?}");
    assert!(
        logged.iter().all(|line| !line.contains(key())),
        "{logged:?}"
    );
}

async fn released_without_a_place(path: &str, headers: Value, body: &'static str) {
    let daemon = vault_with_card("/approved");
    let _phone = PhoneGuard::install();
    let server = Server::new("echo-request").await;
    let cfg = live_config(&daemon, server.address.port(), Clock::new());
    let (proxy, mut client) = launch(&server, cfg);
    client.connect(false);
    let case = format!("{path} {headers} {body}");
    let sent = path.to_owned();
    let worker = std::thread::spawn(move || {
        let reply = client.request(&sent, headers, body);
        (reply, client)
    });
    condition(|| proxy.approval_status().len() == 1).await;
    daemon.state.lock().unwrap().allow_filed("test");
    // The proxy forgets its keys when the client ends, so keep it running.
    let (reply, _client) = worker.join().unwrap();
    assert_eq!(reply["status"], 403, "{case}: {reply}");
    assert_eq!(reply["body"], NO_PLACE, "{case}");
    assert!(!reply.to_string().contains(key()), "{case}: {reply}");
    assert!(
        proxy.state.holds_a_key(),
        "{case}: the vault released the key"
    );
    assert!(server.seen.lock().is_empty(), "{case} was sent");
    assert!(proxy.state.test_fills.lock().is_empty(), "{case}");
    assert!(
        proxy.saved_key_lines().is_empty(),
        "{case}: the name did stand where some key could go"
    );
}

/// Python's `json.dumps` writes an emoji as two `\u` escapes, and some programs
/// send half of such a pair. AFT doesn't change these bodies.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_key_in_a_header_goes_out_next_to_json_with_escaped_emoji() {
    let server = Server::new("binary-request").await;
    let vault = Vault::new();
    let (_proxy, mut client) = start(&server, vault.clone());
    let headers =
        json!({"authorization":format!("Bearer {MARKER}"),"content-type":"application/json"});
    client.connect(false);
    for body in [
        r#"{"text":"\ud83d\ude00"}"#,
        r#"{"\ud83d\ude00":1,"\ud83d\ude01":2}"#,
        r#"{"text":"cut \ud83d"}"#,
        r#"{"text":"\ude00 \ud83d\ud83d\ude00"}"#,
    ] {
        let reply = client.request("/approved", headers.clone(), body);
        assert_eq!(reply["status"], 204, "{body}: {reply}");
        let seen = server.seen.lock().pop().unwrap();
        assert_received_body(&seen, body);
        assert_eq!(
            seen["headers"]["authorization"],
            format!("Bearer {}", key())
        );
    }
    // The same name twice, once as the character and once as its escapes.
    let twice = r#"{"😀":1,"\ud83d\ude00":2}"#;
    assert_eq!(
        client.request("/approved", headers, twice)["status"],
        403,
        "a repeated name is still found"
    );
    assert_eq!(vault.calls.load(Ordering::SeqCst), 4);
    assert!(server.seen.lock().is_empty());

    // AFT writes no key into a body with half of a pair, so nobody is asked.
    let headers = json!({"content-type":"application/json"});
    let whole = format!(r#"{{"text":"\ud83d","key":"{MARKER}"}}"#);
    let reply = client.request("/approved", headers.clone(), &whole);
    assert_eq!(reply["body"], "AFT's secret proxy refused the request: test (localhost). The body is not valid JSON or is larger than 1 MiB, so it could not be checked for a placeholder.");
    assert!(server.seen.lock().is_empty());
    let inside = format!(r#"{{"text":"\ud83d use {MARKER}"}}"#);
    assert_eq!(client.request("/approved", headers, &inside)["status"], 204);
    assert_received_body(&server.seen.lock().pop().unwrap(), &inside);
    assert_eq!(vault.calls.load(Ordering::SeqCst), 4);
}
