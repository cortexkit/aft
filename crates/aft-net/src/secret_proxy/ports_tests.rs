//! Keys whose rule names a port or an IP address, over real TLS connections.
//! `test_upstream` leads the reserved example names and addresses to a server
//! on this computer, which no rule may name.

use super::vault_tests::{live_config, record, Clock, PhoneGuard};
use super::*;
use crate::secret::transport::fake::FakeClaustrum;
use crate::secret::{ConsentOutcome, NotFoundReason, PortTargets};

pub(super) const NAS: &str = "nas.home.example";

pub(super) fn bearer() -> Value {
    json!({"authorization":format!("Bearer {MARKER}")})
}

pub(super) fn rule(label: &str, host: &str, port: u16) -> LabelRule {
    LabelRule {
        label: label.into(),
        host: host.into(),
        port,
        path_prefix: "/approved".into(),
        location: Location::Bearer,
    }
}

/// A vault whose keys may go to these hosts on port 8443.
pub(super) fn vault_with(hosts: &[&str]) -> Arc<Vault> {
    let vault = Vault::new();
    let entries: Vec<_> = hosts
        .iter()
        .map(|host| json!({"host": host, "port": 8443}))
        .collect();
    *vault.port_targets.lock() = Ok(PortTargets::from_entries(&entries));
    vault
}

pub(super) fn start_with(
    cfg: ProxyConfig,
    server: &Server,
    routes: &[&str],
) -> (SecretProxy, Client) {
    let proxy = SecretProxy::start_with_tls(cfg, server.client_tls.clone()).unwrap();
    for host in routes {
        proxy.test_upstream(host, server.address);
    }
    let client = Client::spawn(&proxy, server);
    proxy.arm_command(client.process.id()).unwrap();
    (proxy, client)
}

pub(super) fn start(server: &Server, vault: Arc<Vault>, routes: &[&str]) -> (SecretProxy, Client) {
    let mut cfg = config(vault, 0, &[("test", Location::Bearer)]);
    cfg.test_https_port = None;
    start_with(cfg, server, routes)
}

/// Open a tunnel, and with `unread` prove that the service itself answers it.
pub(super) fn open(client: &mut Client, authority: &str, h2: bool, unread: bool) {
    let reply = client.command(
        json!({"op":"connect","authority":authority,"h2":h2,"trust_upstream_only":unread}),
    );
    assert_eq!(reply["ok"], true, "{authority}: {reply}");
}

pub(super) fn send(client: &mut Client, authority: &str, headers: Value) -> Value {
    client
        .command(json!({"op":"request","authority":authority,"path":"/approved","headers":headers}))
}

fn ports_unknown(proxy: &SecretProxy) -> Vec<String> {
    let lines = proxy.state.test_refusals.lock();
    lines
        .iter()
        .filter(|line| line.contains("reads port 443 only"))
        .cloned()
        .collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_key_reaches_a_named_port_and_an_ip_address() {
    let server = Server::new("echo-request").await;
    let vault = vault_with(&[NAS, "192.0.2.10", "2001:db8::1"]);
    let spelled = "[2001:db8:0:0::1]";
    let routes = [NAS, "192.0.2.10", "[2001:db8::1]", spelled];
    let (proxy, mut client) = start(&server, vault.clone(), &routes);
    for (authority, host, port) in [
        (format!("{NAS}:8443"), NAS, 8443),
        ("192.0.2.10:8443".into(), "192.0.2.10", 8443),
        ("[2001:db8::1]:8443".into(), "2001:db8::1", 8443),
        (format!("{spelled}:8443"), "2001:db8::1", 8443),
        ("192.0.2.10:443".into(), "192.0.2.10", 443),
        ("[2001:db8::1]:443".into(), "2001:db8::1", 443),
    ] {
        vault
            .rules
            .lock()
            .insert("test".into(), rule("test", host, port));
        for h2 in [false, true] {
            open(&mut client, &authority, h2, false);
            let reply = send(&mut client, &authority, bearer());
            assert_eq!(reply["status"], 200, "{authority}: {reply}");
            assert!(
                !reply.to_string().contains(std::str::from_utf8(K1).unwrap()),
                "the key is scrubbed from the reply"
            );
            let seen = server.seen.lock().pop().unwrap();
            assert_eq!(
                seen["headers"]["authorization"],
                format!("Bearer {}", std::str::from_utf8(K1).unwrap()),
                "{authority}"
            );
        }
        let audit = vault.audits.lock().last().cloned().unwrap();
        assert_eq!(audit.port, Some(port));
        assert_eq!(audit.decision, secret_rules::audit::Decision::Substituted);
    }
    assert_eq!(*vault.port_asks.lock(), [["test"]], "one ask, by name");
    assert!(proxy.saved_key_lines().is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn other_ports_and_other_hosts_stay_unread() {
    let server = Server::new("echo-request").await;
    let vault = vault_with(&[NAS]);
    let (proxy, mut client) = start(&server, vault.clone(), &[NAS, "other.test", "192.0.2.10"]);
    for (host, port) in [(NAS, 9443), ("other.test", 8443), ("192.0.2.10", 8443)] {
        let authority = format!("{host}:{port}");
        open(&mut client, &authority, false, true);
        assert_eq!(send(&mut client, &authority, bearer())["status"], 200);
        let seen = server.seen.lock().pop().unwrap();
        assert_eq!(
            seen["headers"]["authorization"],
            format!("Bearer {MARKER}"),
            "{authority} is passed on as it was sent"
        );
        assert_eq!(
            proxy.saved_key_lines().last().unwrap(),
            &format!("The saved key `test` can't be filled in for {authority}: the key isn't allowed for this port. AFT can't see this connection: if the request named the key, it went out with the key's name as plain text.")
        );
    }
    assert_eq!(vault.calls.load(Ordering::SeqCst), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn another_spelling_never_opens_the_named_port() {
    let server = Server::new("plain").await;
    let vault = vault_with(&["192.0.2.10", "*.home.example"]);
    let (proxy, _client) = start(&server, vault, &[]);
    for (text, opened) in [
        ("192.0.2.10:8443", Some("192.0.2.10")),
        // These are read as the plain form, and the proxy connects to that.
        ("192.0.2.10:08443", Some("192.0.2.10")),
        ("1\u{ff19}2.0.2.10:8443", Some("192.0.2.10")),
        ("[::ffff:192.0.2.10]:8443", None),
        ("[64:ff9b::192.0.2.10]:8443", None),
        ("3221225994:8443", None),
        ("192.0.522:8443", None),
        ("0300.0.2.10:8443", None),
        ("192.0.2.10.:8443", None),
        ("user@192.0.2.10:8443", None),
        ("192.0.2.10:443:8443", None),
        ("nas.home.example:8443", Some(NAS)),
        ("NAS.Home.Example:8443", Some(NAS)),
        ("nas.home.example:9443", None),
        ("home.example:8443", None),
        ("a.nas.home.example:8443", None),
        ("x-home.example:8443", None),
        ("nas.home.example.evil.test:8443", None),
    ] {
        let mut host = None;
        if let Ok(authority) = ConnectAuthority::parse(text) {
            if proxy.state.opens(&authority).await {
                assert_eq!(authority.port, 8443, "{text}");
                host = Some(authority.host);
            }
        }
        assert_eq!(host.as_deref(), opened, "{text}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_request_for_another_host_or_port_is_refused_in_an_opened_tunnel() {
    let server = Server::new("echo-request").await;
    let authority = format!("{NAS}:8443");
    let command = || {
        let vault = vault_with(&[NAS]);
        let (proxy, client) = start(&server, vault.clone(), &[NAS]);
        let rules = &vault.rules;
        rules.lock().insert("test".into(), rule("test", NAS, 8443));
        (proxy, client)
    };
    for h2 in [false, true] {
        let (_proxy, mut client) = command();
        for (host, sent) in [
            ("NAS.HOME.EXAMPLE:8443", true),
            (NAS, true),
            ("other.test", false),
            ("nas.home.example:443", false),
            ("nas.home.example:9443", false),
            ("192.0.2.10:8443", false),
            ("nas.home.example.", false),
            ("nas.home.example.:8443", false),
        ] {
            open(&mut client, &authority, h2, false);
            let reply = client.command(json!({"op":"request","path":"/approved",
                "authority":if h2 { host } else { &authority },
                "host_override":host,"headers":bearer()}));
            let expected = if sent { 200 } else { 403 };
            assert_eq!(reply["status"], expected, "h2={h2} {host}: {reply}");
            let seen = std::mem::take(&mut *server.seen.lock());
            assert_eq!(seen.len(), usize::from(sent), "h2={h2} {host}");
        }
    }
    // Two requests in one write, the second for another host.
    let (_proxy, mut client) = command();
    let connect = json!({"op":"connect","authority":authority,"raw":true});
    assert_eq!(client.command(connect)["ok"], true);
    let request = |host: &str| {
        format!("GET /approved HTTP/1.1\r\nHost: {host}\r\nAuthorization: Bearer {MARKER}\r\n")
    };
    let wire = format!(
        "{}\r\n{}Connection: close\r\n\r\n",
        request(&authority),
        request("other.test")
    );
    let reply = client.command(json!({"op":"raw","wire":wire}));
    assert!(reply["wire"].as_str().unwrap().contains("HTTP/1.1 403"));
    let seen = server.seen.lock();
    assert_eq!(seen.len(), 1);
    assert_eq!(seen[0]["headers"]["host"], authority);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_tunnel_to_port_443_never_asks_for_ports() {
    let server = Server::new("echo-request").await;
    let vault = vault_with(&[NAS]);
    let (_proxy, mut client) = start(&server, vault.clone(), &[NAS]);
    open(&mut client, &format!("{NAS}:443"), false, false);
    assert!(vault.port_asks.lock().is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_key_without_the_port_refuses_the_request_in_an_opened_tunnel() {
    let server = Server::new("echo-request").await;
    let vault = vault_with(&[NAS]);
    *vault.not_found.lock() = Some(NotFoundReason::OtherDestination);
    let (proxy, mut client) = start(&server, vault, &[NAS]);
    let authority = format!("{NAS}:8443");
    open(&mut client, &authority, false, false);
    let reply = send(&mut client, &authority, bearer());
    assert_eq!(reply["status"], 403, "{reply}");
    assert_eq!(
        reply["body"],
        "AFT's secret proxy refused the request: test (nas.home.example). The key isn't allowed for this port."
    );
    assert!(server.seen.lock().is_empty());
    assert_eq!(
        proxy.saved_key_lines(),
        ["The saved key `test` wasn't filled in for nas.home.example:8443: the key isn't allowed for this port. The request wasn't sent. Ask the person to save the key for this port too, under another name."]
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_service_without_a_certificate_for_its_address_gets_nothing() {
    for (host, name) in [
        ("192.0.2.10", "192.0.2.10"),
        ("[2001:db8::1]", "2001:db8::1"),
    ] {
        let server = Server::new("wrong-name").await;
        let vault = vault_with(&[name]);
        let (proxy, mut client) = start(&server, vault.clone(), &[host]);
        vault
            .rules
            .lock()
            .insert("test".into(), rule("test", name, 8443));
        let authority = format!("{host}:8443");
        open(&mut client, &authority, false, false);
        assert_eq!(send(&mut client, &authority, bearer())["status"], 403);
        assert!(server.seen.lock().is_empty());
        assert!(proxy.state.test_refusals.lock()[0].contains("reason=upstream_tls"));
        assert_eq!(vault.calls.load(Ordering::SeqCst), 0);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn parallel_tunnels_share_one_answer_until_its_time_is_over() {
    let server = Server::new("plain").await;
    let vault = vault_with(&[NAS]);
    let (proxy, _client) = start(&server, vault.clone(), &[NAS]);
    let open_eight = || async {
        let state = &proxy.state;
        futures_util::future::join_all((0..8u16).map(|index| async move {
            let port = if index % 2 == 0 { 8443 } else { 9443 };
            let host = NAS.to_owned();
            state.opens(&ConnectAuthority { host, port }).await
        }))
        .await
    };
    let expected = [true, false, true, false, true, false, true, false];
    assert_eq!(open_eight().await, expected);
    assert_eq!(open_eight().await, expected);
    assert_eq!(vault.port_asks.lock().len(), 1);
    // The person removed the port meanwhile.
    *vault.port_targets.lock() = Ok(PortTargets::default());
    proxy.state.ports.0.lock().await.until = None;
    assert_eq!(open_eight().await, [false; 8]);
    assert_eq!(vault.port_asks.lock().len(), 2);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn without_an_answer_a_tunnel_stays_unread_and_the_log_says_why() {
    for (reachable, start_of_line) in [
        (
            true,
            "secret proxy reads port 443 only reason=vault_too_old code=unknown_method",
        ),
        (
            false,
            "secret proxy reads port 443 only reason=vault_unreachable code=",
        ),
    ] {
        let daemon = FakeClaustrum::start();
        let state = daemon.state.clone();
        let server = Server::new("echo-request").await;
        let mut cfg = live_config(&daemon, 0, Clock::new());
        cfg.test_https_port = None;
        if !reachable {
            drop(daemon);
        }
        let (proxy, mut client) = start_with(cfg, &server, &[NAS]);
        let authority = format!("{NAS}:8443");
        for _ in 0..2 {
            open(&mut client, &authority, false, true);
        }
        let logged = ports_unknown(&proxy);
        assert_eq!(logged.len(), 1, "{logged:?}");
        assert!(logged[0].starts_with(start_of_line), "{logged:?}");
        assert_eq!(state.lock().unwrap().port_asks, usize::from(reachable));
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_named_port_waits_for_the_same_approval_as_port_443() {
    let daemon = FakeClaustrum::start();
    {
        let mut state = daemon.state.lock().unwrap();
        let mut key = record("authorization_bearer");
        key.host = "2001:db8::1".into();
        state.record = Some(key);
        state.rule_port = Some(8443);
        state.port_targets =
            Some(json!({"result":{"targets":[{"host":"2001:db8::1","port":8443}]}}));
    }
    let phone = PhoneGuard::install();
    let server = Server::new("echo-request").await;
    let mut cfg = live_config(&daemon, 0, Clock::new());
    cfg.test_https_port = None;
    let (_proxy, mut client) = start_with(cfg, &server, &["[2001:db8::1]"]);
    let authority = "[2001:db8::1]:8443";
    open(&mut client, authority, false, false);
    let worker = std::thread::spawn(move || send(&mut client, authority, bearer()));
    phone.phone.card(1).await;
    assert!(server.seen.lock().is_empty());
    phone.phone.decide(&daemon, 1, ConsentOutcome::Answered);
    assert_eq!(worker.join().unwrap()["status"], 200);
    assert_eq!(server.seen.lock().len(), 1);
    let state = daemon.state.lock().unwrap();
    assert_eq!(
        state.params[1]["target"],
        json!({"scheme":"https","host":"2001:db8::1","port":8443,"path":"/approved"})
    );
    assert_eq!(state.connections, 1, "both methods use one connection");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn plain_text_on_a_named_port_reaches_nobody() {
    let server = Server::new("plain").await;
    let service = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    service.set_nonblocking(true).unwrap();
    let vault = vault_with(&[NAS]);
    let (proxy, mut client) = start(&server, vault.clone(), &[]);
    proxy.test_upstream(NAS, service.local_addr().unwrap());
    let wire = format!(
        "CONNECT {NAS}:8443 HTTP/1.1\r\nHost: {NAS}:8443\r\nProxy-Authorization: Basic <login>\r\n\r\nGET /approved HTTP/1.1\r\nHost: {NAS}\r\nAuthorization: Bearer {MARKER}\r\n\r\n"
    );
    // The connection ends, which the client can also see as a reset.
    let reply = client.command(json!({"op":"plain","wire":wire}));
    assert!(
        reply["error"] == true || reply["wire"].as_str().unwrap().starts_with("HTTP/1.1 200"),
        "{reply}"
    );
    assert_eq!(vault.port_asks.lock().len(), 1);
    assert_eq!(vault.calls.load(Ordering::SeqCst), 0);
    assert_eq!(
        service.accept().unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock,
        "the service was never contacted"
    );
}
