//! Saved keys behind a company proxy. Each test runs in a process of its own,
//! because the company's proxy comes from the environment.

use super::*;
use aft_base::test_proxy::{alone, Behavior, TestProxy, REFUSES, WANTS_SIGN_IN};

/// The server's certificate names it. No name server knows it, so only the
/// company's proxy can lead there.
const HOST: &str = "other.test";

fn run(test: impl std::future::Future<Output = ()>) {
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap()
        .block_on(test);
}

struct Command {
    server: Server,
    vault: Arc<Vault>,
    proxy: SecretProxy,
    client: Client,
}

impl Command {
    /// A command with a key that is saved for [`HOST`].
    async fn start() -> Self {
        let server = Server::new("echo-request-h1").await;
        let vault = Vault::new();
        let config = config(vault.clone(), 443, &[("test", Location::Bearer)]);
        vault.rules.lock().get_mut("test").unwrap().host = HOST.into();
        let proxy = SecretProxy::start_with_tls(config, server.client_tls.clone()).unwrap();
        let client = Client::spawn(&proxy, &server);
        proxy.arm_command(client.process.id()).unwrap();
        Self {
            server,
            vault,
            proxy,
            client,
        }
    }

    fn connect(&mut self, port: u16, tunnel: bool) {
        let authority = format!("{HOST}:{port}");
        let reply = self
            .client
            .command(json!({"op":"connect", "authority":authority, "trust_upstream_only":tunnel}));
        assert_eq!(reply["ok"], true, "{reply}");
    }

    fn request_with_key(&mut self) -> Value {
        self.client.command(json!({
            "op":"request", "authority":format!("{HOST}:443"), "path":"/approved/thing",
            "headers":{"authorization":format!("Bearer {MARKER}")}
        }))
    }
}

#[test]
fn a_company_proxy_gets_only_the_servers_name_and_never_a_key() {
    if !alone("secret_proxy::tests::upstream_tests::a_company_proxy_gets_only_the_servers_name_and_never_a_key")
    {
        return;
    }
    run(async {
        let mut command = Command::start().await;
        let company = TestProxy::start(Behavior::ConnectTo(command.server.address));
        std::env::set_var("HTTPS_PROXY", company.url_with_sign_in("name", "password"));

        command.connect(443, false);
        let reply = command.request_with_key();
        assert_eq!(reply["status"], 200, "{reply}");
        let seen = command.server.seen.lock().last().unwrap().clone();
        assert_eq!(seen["headers"]["authorization"], "Bearer test-key-12345678");
        assert!(seen["headers"]["proxy-authorization"].is_null(), "{seen}");

        // A connection that AFT doesn't look into takes the same way.
        command.connect(8443, true);

        // This address is public, but the proxy still gets the name.
        command
            .proxy
            .test_upstream(HOST, SocketAddr::from(([203, 0, 113, 9], 443)));
        command.connect(443, false);
        assert_eq!(command.request_with_key()["status"], 200);

        let to_443 = format!("CONNECT {HOST}:443 HTTP/1.1");
        assert_eq!(
            company.requests(),
            [
                to_443.clone(),
                format!("CONNECT {HOST}:8443 HTTP/1.1"),
                to_443
            ]
        );
        let seen = company.everything_seen();
        let contains = |text: &[u8]| seen.windows(text.len()).any(|part| part == text);
        for hidden in [K1, MARKER.as_bytes(), b"approved", b"Bearer"] {
            assert!(!contains(hidden));
        }
        assert!(contains(b"Proxy-Authorization: Basic bmFtZTpwYXNzd29yZA=="));

        // A server inside the network is reached without the proxy.
        let address = command.server.address;
        command.proxy.test_upstream(HOST, address);
        command.connect(443, false);
        assert_eq!(command.request_with_key()["status"], 200);
        assert_eq!(company.connections(), 3);
    });
}

#[test]
fn a_company_proxy_that_fails_gives_the_refusal_for_an_unreachable_host() {
    if !alone("secret_proxy::tests::upstream_tests::a_company_proxy_that_fails_gives_the_refusal_for_an_unreachable_host")
    {
        return;
    }
    run(async {
        let mut command = Command::start().await;
        let closed = std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap();
        for company in [
            format!("http://{closed}"),
            TestProxy::start(WANTS_SIGN_IN).url_with_sign_in("name", "password"),
            TestProxy::start(REFUSES).url(),
            "socks4://127.0.0.1:1080".into(),
        ] {
            std::env::set_var("HTTPS_PROXY", &company);
            command.connect(443, false);
            let reply = command.request_with_key();
            assert_eq!(reply["status"], 403, "{company}: {reply}");
            let body = reply["body"].as_str().unwrap();
            assert!(
                body.contains("AFT could not connect to the host."),
                "{body}"
            );
            assert!(!body.contains("password"), "{body}");
        }
        assert!(command.server.seen.lock().is_empty());
        let sent = |record: &secret_rules::audit::AuditRecordV1| {
            record.decision == secret_rules::audit::Decision::Substituted
        };
        assert!(!command.vault.audits.lock().iter().any(sent));
    });
}

/// The company's proxy runs on this computer, and the name leads it to a service
/// here that the command's sandbox closes. AFT itself can't resolve the name.
#[test]
fn a_company_proxy_opens_no_port_that_the_sandbox_forbids() {
    if !alone("secret_proxy::tests::upstream_tests::a_company_proxy_opens_no_port_that_the_sandbox_forbids")
    {
        return;
    }
    run(async {
        let server = Server::new("echo-request-h1").await;
        let port = server.address.port();
        let mut config = config(Vault::new(), 443, &[("test", Location::Bearer)]);
        config.forbidden_loopback_ports = vec![port];
        let proxy = SecretProxy::start_with_tls(config, server.client_tls.clone()).unwrap();
        let mut client = Client::spawn(&proxy, &server);
        proxy.arm_command(client.process.id()).unwrap();
        let mut connect = |host: &str| {
            client.command(json!({
                "op":"connect", "authority":format!("{host}:{port}"), "trust_upstream_only":true
            }))
        };
        // Straight to this computer the port is closed.
        assert_ne!(connect("127.0.0.1")["ok"], true);

        let company = TestProxy::start(Behavior::ConnectTo(server.address));
        std::env::set_var("HTTPS_PROXY", company.url());
        let reply = connect(HOST);
        assert_ne!(reply["ok"], true, "{:?} {reply}", company.requests());

        // One elsewhere can only reach services of other computers.
        std::env::set_var("HTTPS_PROXY", "http://203.0.113.9:8080");
        let authority = ConnectAuthority::parse(&format!("{HOST}:{port}")).unwrap();
        let route = proxy.state.upstream_route(&authority).await;
        assert!(matches!(route, Ok(upstream::Route::Through(_))));
    });
}
