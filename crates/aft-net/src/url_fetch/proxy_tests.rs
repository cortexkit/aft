//! URL fetches behind a company proxy. Each test runs in a process of its own,
//! because the proxy comes from the environment.

use super::deadline_tests::serve;
use super::*;
use aft_base::test_proxy::{alone, Behavior, TestProxy, REFUSES, WANTS_SIGN_IN};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicUsize, Ordering};

const PUBLIC: Ipv4Addr = Ipv4Addr::new(203, 0, 113, 9);
const PRIVATE: Ipv4Addr = Ipv4Addr::new(10, 1, 2, 3);

/// A web server that counts its connections. A path that ends in `/to/<url>`
/// redirects there, every other one is a document.
fn server() -> (SocketAddr, Arc<AtomicUsize>) {
    let connections = Arc::new(AtomicUsize::new(0));
    let count = connections.clone();
    let address = serve(move |path, mut stream| {
        count.fetch_add(1, Ordering::SeqCst);
        let answer = match path.split_once("/to/") {
            Some((_, target)) => format!(
                "HTTP/1.1 302 Found\r\nlocation: {target}\r\ncontent-length: 0\r\nconnection: close\r\n\r\n"
            ),
            None => "HTTP/1.1 200 OK\r\ncontent-type: text/markdown\r\ncontent-length: 6\r\nconnection: close\r\n\r\n# Doc\n".into(),
        };
        let _ = stream.write_all(answer.as_bytes());
    });
    (address, connections)
}

/// Finds `docs.test` at a public address and `wiki.test` at a private one, and
/// no other name.
fn names() -> UrlFetchOptions {
    UrlFetchOptions {
        lookup_override: Some(Arc::new(|host: &str| match host {
            "docs.test" => Ok(vec![PUBLIC.into()]),
            "wiki.test" => Ok(vec![PRIVATE.into()]),
            _ => Err(io::Error::other("unknown name")),
        })),
        ..Default::default()
    }
}

fn fetch(url: &str, options: UrlFetchOptions) -> Result<String, String> {
    let storage = tempfile::tempdir().unwrap();
    fetch_url_to_cache(url, storage.path(), options)
        .map(|path| fs::read_to_string(path).unwrap())
        .map_err(|error| error.to_string())
}

/// Nothing proves later on that the server has the name, so the proxy gets the
/// address that was checked.
#[test]
fn a_readable_page_goes_through_the_proxy_by_its_checked_address() {
    if !alone(
        "url_fetch::proxy_tests::a_readable_page_goes_through_the_proxy_by_its_checked_address",
    ) {
        return;
    }
    let (address, connections) = server();
    let proxy = TestProxy::start(Behavior::ConnectTo(address));
    std::env::set_var("ALL_PROXY", proxy.url());
    assert_eq!(fetch("http://docs.test/a.md", names()).unwrap(), "# Doc\n");
    // A redirect to a path is one on the server with the name.
    assert_eq!(
        fetch("http://docs.test:8080/to//b.md?c=1", names()).unwrap(),
        "# Doc\n"
    );
    assert_eq!(
        proxy.requests(),
        [
            "GET http://203.0.113.9/a.md HTTP/1.1",
            "GET http://203.0.113.9:8080/to//b.md?c=1 HTTP/1.1",
            "GET http://203.0.113.9:8080/b.md?c=1 HTTP/1.1"
        ]
    );
    let seen = String::from_utf8(proxy.everything_seen())
        .unwrap()
        .to_lowercase();
    assert_eq!(seen.matches("\r\nhost: docs.test\r\n").count(), 1);
    assert_eq!(seen.matches("\r\nhost: docs.test:8080\r\n").count(), 2);
    assert_eq!(seen.matches("\r\nhost:").count(), 3);

    let refusal = "This computer can't look up unknown.test, so AFT can't check where this http:// address leads. Use https:// if the site has it.";
    assert_eq!(fetch("http://unknown.test/", names()).unwrap_err(), refusal);
    assert_eq!(proxy.connections(), 3);

    std::env::set_var("NO_PROXY", "docs.test");
    let mut direct = names();
    direct.connect_overrides = vec![("docs.test".into(), address)];
    assert_eq!(fetch("http://docs.test/b.md", direct).unwrap(), "# Doc\n");
    assert_eq!(
        (proxy.connections(), connections.load(Ordering::SeqCst)),
        (3, 4)
    );
}

#[test]
fn a_proxy_opens_no_way_to_private_hosts() {
    if !alone("url_fetch::proxy_tests::a_proxy_opens_no_way_to_private_hosts") {
        return;
    }
    let (address, connections) = server();
    let proxy = TestProxy::start(Behavior::ConnectTo(address));
    std::env::set_var("ALL_PROXY", proxy.url());
    let refused = [
        "http://wiki.test/",
        "http://10.1.2.3/",
        "http://127.0.0.1/",
        "http://127.1/",
        "http://[::1]/",
        "http://[::ffff:10.1.2.3]/",
        "http://169.254.169.254/",
        "http://100.64.0.1/",
        "http://localhost/",
        "http://app.localhost/",
        "http://printer.local/",
        "http://intranet/",
        "http://intranet./",
        "http://metadata.google.internal/",
        "http://router.home.arpa/",
    ];
    for url in refused {
        let error = fetch(url, names()).unwrap_err();
        assert!(
            error.starts_with("Blocked private URL host")
                || error.starts_with("Failed to resolve URL host"),
            "{url}: {error}"
        );
    }
    assert_eq!(proxy.connections(), 0);

    // A public page may not lead there either.
    for (index, url) in refused.iter().enumerate() {
        assert!(fetch(&format!("http://docs.test/to/{url}"), names()).is_err());
        assert_eq!(proxy.connections(), index + 1, "{url}");
    }
    assert_eq!(connections.load(Ordering::SeqCst), refused.len());
}

#[test]
fn an_allowed_private_host_is_reached_without_the_proxy() {
    if !alone("url_fetch::proxy_tests::an_allowed_private_host_is_reached_without_the_proxy") {
        return;
    }
    let (address, connections) = server();
    let proxy = TestProxy::start(Behavior::ConnectTo(address));
    std::env::set_var("ALL_PROXY", proxy.url());
    let options = || UrlFetchOptions {
        allow_private: true,
        connect_overrides: vec![("wiki.test".into(), address)],
        ..names()
    };
    assert_eq!(fetch("http://wiki.test/", options()).unwrap(), "# Doc\n");
    let literal = format!("http://{address}/");
    assert_eq!(fetch(&literal, options()).unwrap(), "# Doc\n");
    assert_eq!(
        (proxy.connections(), connections.load(Ordering::SeqCst)),
        (0, 2)
    );

    assert_eq!(fetch("http://docs.test/", options()).unwrap(), "# Doc\n");
    assert_eq!(proxy.connections(), 1);
}

#[test]
fn a_failing_proxy_is_never_passed_by() {
    if !alone("url_fetch::proxy_tests::a_failing_proxy_is_never_passed_by") {
        return;
    }
    let (address, connections) = server();
    // The server could be reached without the proxy.
    let options = || UrlFetchOptions {
        connect_overrides: vec![("docs.test".into(), address)],
        ..names()
    };
    let port = address.port();
    let urls = [
        format!("http://docs.test:{port}/a.md"),
        format!("https://docs.test:{port}/a.md"),
    ];

    let closed = TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap();
    std::env::set_var("ALL_PROXY", format!("http://name:secret@{closed}"));
    for url in &urls {
        assert_eq!(
            fetch(url, options()).unwrap_err(),
            format!(
                "Failed to fetch {url}: The proxy http://{closed} from the environment variables didn't answer."
            )
        );
    }

    for behavior in [WANTS_SIGN_IN, REFUSES] {
        let proxy = TestProxy::start(behavior);
        std::env::set_var("ALL_PROXY", proxy.url_with_sign_in("name", "secret"));
        for url in &urls {
            let error = fetch(url, options()).unwrap_err();
            assert!(!error.contains("secret"), "{error}");
        }
        // The same wrong password isn't sent again and again.
        assert_eq!(proxy.connections(), urls.len());
    }

    let silent = TestProxy::start(Behavior::Silent);
    std::env::set_var("ALL_PROXY", silent.url());
    let budget = aft_base::bounded_io::Budget::after(deadline_tests::CALL_BUDGET);
    let _call = aft_base::bounded_io::enter(Some(budget));
    let error = fetch(&urls[1], options()).unwrap_err();
    assert!(error.contains("timed out in the connect phase"), "{error}");
    assert!(silent.connections() > 0);
    assert_eq!(connections.load(Ordering::SeqCst), 0);
}

/// An encrypted web server for `names`, and the TLS settings that trust it. Every
/// answer is a document.
fn https_server(names: &[&str]) -> (SocketAddr, rustls::ClientConfig) {
    aft_base::platform_tls::install_default_provider();
    let names: Vec<_> = names.iter().map(|name| name.to_string()).collect();
    let certified = rcgen::generate_simple_self_signed(names).unwrap();
    let certificate = certified.cert.der().clone();
    let key = rustls::pki_types::PrivatePkcs8KeyDer::from(certified.key_pair.serialize_der());
    let config = rustls::ServerConfig::builder()
        .with_no_client_auth()
        .with_single_cert(vec![certificate.clone()], key.into())
        .unwrap();
    let config = Arc::new(config);
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    thread::spawn(move || {
        for socket in listener.incoming().flatten() {
            let connection = rustls::ServerConnection::new(config.clone()).unwrap();
            let mut stream = rustls::StreamOwned::new(connection, socket);
            let mut head = Vec::new();
            let mut byte = [0];
            while !head.ends_with(b"\r\n\r\n") && stream.read_exact(&mut byte).is_ok() {
                head.push(byte[0]);
            }
            let _ = stream.write_all(
                b"HTTP/1.1 200 OK\r\ncontent-type: text/markdown\r\ncontent-length: 6\r\n\r\n# Doc\n",
            );
            let _ = stream.flush();
            // Until the client has read it and hangs up.
            let _ = stream.read(&mut byte);
        }
    });
    let mut roots = rustls::RootCertStore::empty();
    roots.add(certificate).unwrap();
    let trusting = rustls::ClientConfig::builder()
        .with_root_certificates(roots)
        .with_no_client_auth();
    (address, trusting)
}

#[test]
fn an_encrypted_page_goes_through_the_proxy_by_name() {
    if !alone("url_fetch::proxy_tests::an_encrypted_page_goes_through_the_proxy_by_name") {
        return;
    }
    let (address, trusting) =
        https_server(&["docs.test", "only-the-proxy-knows.test", "slow.test"]);
    let proxy = TestProxy::start(Behavior::ConnectTo(address));
    std::env::set_var("HTTPS_PROXY", proxy.url());
    let options = || UrlFetchOptions {
        tls_config: Some(trusting.clone()),
        ..names()
    };
    for host in ["docs.test", "only-the-proxy-knows.test"] {
        let url = format!("https://{host}/a.md?token=visible-to-the-server");
        assert_eq!(fetch(&url, options()).unwrap(), "# Doc\n");
    }
    // A name server that never answers doesn't use up the fetch's time.
    let slow = UrlFetchOptions {
        lookup_override: Some(Arc::new(|_: &str| {
            thread::sleep(Duration::from_secs(60));
            Err(io::Error::other("too late"))
        })),
        ..options()
    };
    assert_eq!(fetch("https://slow.test/a.md", slow).unwrap(), "# Doc\n");
    assert_eq!(
        proxy.requests(),
        [
            "CONNECT docs.test:443 HTTP/1.1",
            "CONNECT only-the-proxy-knows.test:443 HTTP/1.1",
            "CONNECT slow.test:443 HTTP/1.1"
        ]
    );
    let seen = proxy.everything_seen();
    assert!(!String::from_utf8_lossy(&seen).contains("visible-to"));
}

#[test]
fn a_server_that_nobody_checked_cannot_be_reached() {
    let (address, connections) = server();
    let approved = Arc::new(ApprovedHosts::default());
    let client = build_client(&names(), approved.clone(), Arc::default(), false, None).unwrap();
    let url = format!("http://{address}/");
    assert!(client.get(&url).send().is_err());
    assert_eq!(connections.load(Ordering::SeqCst), 0);

    approved.set_route(&Url::parse(&url).unwrap(), None, None);
    assert!(client.get(&url).send().is_ok());
}

fn answering(lookup: HostLookup) -> UrlFetchOptions {
    UrlFetchOptions {
        lookup_override: Some(lookup),
        ..Default::default()
    }
}

/// An ordinary HTTP proxy on this computer. It looks names up itself, and for it
/// every name leads to `service`, as with a name server that gives AFT one answer
/// and the proxy another. A numeric address is refused, so a fetch that sends the
/// address AFT has checked doesn't get to the service.
fn resolving_proxy(service: SocketAddr) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    thread::spawn(move || {
        for mut client in listener.incoming().flatten() {
            thread::spawn(move || {
                let mut head = Vec::new();
                let mut byte = [0];
                while !head.ends_with(b"\r\n\r\n") {
                    if client.read_exact(&mut byte).is_err() {
                        return;
                    }
                    head.push(byte[0]);
                }
                let text = String::from_utf8(head.clone()).unwrap();
                let target = text.split(' ').nth(1).unwrap().to_owned();
                let host = Url::parse(&target).unwrap().host_str().unwrap().to_owned();
                if host.parse::<Ipv4Addr>().is_ok() {
                    let _ = client.write_all(
                        b"HTTP/1.1 502 Bad Gateway\r\ncontent-length: 0\r\nconnection: close\r\n\r\n",
                    );
                    return;
                }
                let mut server = TcpStream::connect(service).unwrap();
                server.write_all(&head).unwrap();
                let _ = io::copy(&mut server, &mut client);
            });
        }
    });
    url
}

/// The name itself says where it leads. AFT's own lookup fails, as with a name
/// server that drops private answers or knows no internet names.
#[test]
fn a_name_that_spells_a_private_address_is_refused() {
    if !alone("url_fetch::proxy_tests::a_name_that_spells_a_private_address_is_refused") {
        return;
    }
    let (service, connections) = server();
    std::env::set_var("HTTP_PROXY", resolving_proxy(service));
    let unknown: HostLookup = Arc::new(|_| Err(io::Error::other("unknown name")));
    let mut got = Vec::new();
    for url in [
        "http://127.0.0.1.nip.io:8080/",
        "http://169.254.169.254.nip.io/latest/meta-data/iam/",
        "http://10-0-0-5.sslip.io/",
        "http://localtest.me/",
        "http://metadata.goog/computeMetadata/v1/",
    ] {
        got.push((url, fetch(url, answering(unknown.clone()))));
    }
    assert_eq!(connections.load(Ordering::SeqCst), 0, "{got:#?}");
}

/// The name server answers with a private address, but only after the three
/// seconds that a lookup has when a proxy is set.
#[test]
fn a_late_private_answer_still_refuses_the_name() {
    if !alone("url_fetch::proxy_tests::a_late_private_answer_still_refuses_the_name") {
        return;
    }
    let late: HostLookup = Arc::new(|_| {
        thread::sleep(Duration::from_millis(3500));
        Ok(vec![Ipv4Addr::LOCALHOST.into()])
    });
    // Without a proxy the late answer is waited for, and refuses the name.
    let refused = fetch("http://slow.attacker.test/", answering(late.clone())).unwrap_err();
    assert!(refused.starts_with("Blocked private URL host"), "{refused}");

    let (service, connections) = server();
    std::env::set_var("HTTP_PROXY", resolving_proxy(service));
    let got = fetch("http://slow.attacker.test/", answering(late));
    assert_eq!(connections.load(Ordering::SeqCst), 0, "{got:?}");
}

/// The name server gives AFT a public address and the proxy a private one.
#[test]
fn a_second_answer_of_the_name_server_opens_nothing_through_a_proxy() {
    if !alone(
        "url_fetch::proxy_tests::a_second_answer_of_the_name_server_opens_nothing_through_a_proxy",
    ) {
        return;
    }
    let (service, connections) = server();
    std::env::set_var("HTTP_PROXY", resolving_proxy(service));
    let public: HostLookup = Arc::new(|_| Ok(vec![PUBLIC.into()]));
    let got = fetch("http://rebinding.attacker.test/", answering(public));
    assert_eq!(connections.load(Ordering::SeqCst), 0, "{got:?}");
}
