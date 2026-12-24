//! URL fetches behind a company proxy. Each test runs in a process of its own,
//! because the proxy comes from the environment.

use super::deadline_tests::serve;
use super::*;
use aft_base::test_proxy::{alone, Behavior, TestProxy, REFUSES, WANTS_SIGN_IN};
use std::net::TcpListener;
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

#[test]
fn public_and_unknown_names_go_through_the_proxy_by_name() {
    if !alone("url_fetch::proxy_tests::public_and_unknown_names_go_through_the_proxy_by_name") {
        return;
    }
    let (address, connections) = server();
    let proxy = TestProxy::start(Behavior::ConnectTo(address));
    std::env::set_var("ALL_PROXY", proxy.url());
    for host in ["docs.test", "only-the-proxy-knows.test"] {
        assert_eq!(
            fetch(&format!("http://{host}/a.md"), names()).unwrap(),
            "# Doc\n"
        );
    }
    assert_eq!(
        proxy.requests(),
        [
            "GET http://docs.test/a.md HTTP/1.1",
            "GET http://only-the-proxy-knows.test/a.md HTTP/1.1"
        ]
    );

    // A name server that never answers doesn't use up the fetch's time.
    let slow = UrlFetchOptions {
        lookup_override: Some(Arc::new(|_: &str| {
            thread::sleep(Duration::from_secs(60));
            Err(io::Error::other("too late"))
        })),
        ..Default::default()
    };
    assert_eq!(fetch("http://slow.test/a.md", slow).unwrap(), "# Doc\n");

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

#[test]
fn a_company_proxy_sees_only_the_name_of_an_https_server() {
    if !alone("url_fetch::proxy_tests::a_company_proxy_sees_only_the_name_of_an_https_server") {
        return;
    }
    aft_base::platform_tls::install_default_provider();
    let certified = rcgen::generate_simple_self_signed(["docs.test".to_owned()]).unwrap();
    let certificate = certified.cert.der().clone();
    let key = rustls::pki_types::PrivatePkcs8KeyDer::from(certified.key_pair.serialize_der());
    let config = rustls::ServerConfig::builder()
        .with_no_client_auth()
        .with_single_cert(vec![certificate.clone()], key.into())
        .unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    thread::spawn(move || {
        let (socket, _) = listener.accept().unwrap();
        let connection = rustls::ServerConnection::new(Arc::new(config)).unwrap();
        let mut stream = rustls::StreamOwned::new(connection, socket);
        let mut head = Vec::new();
        while !head.ends_with(b"\r\n\r\n") {
            let mut byte = [0];
            stream.read_exact(&mut byte).unwrap();
            head.push(byte[0]);
        }
        assert!(head.starts_with(b"GET /a.md?token=visible-to-the-server"));
        stream
            .write_all(b"HTTP/1.1 200 OK\r\ncontent-type: text/markdown\r\ncontent-length: 6\r\n\r\n# Doc\n")
            .unwrap();
        stream.flush().unwrap();
        let _ = stream.read(&mut [0]);
    });
    let mut roots = rustls::RootCertStore::empty();
    roots.add(certificate).unwrap();
    let options = UrlFetchOptions {
        tls_config: Some(
            rustls::ClientConfig::builder()
                .with_root_certificates(roots)
                .with_no_client_auth(),
        ),
        ..names()
    };

    let proxy = TestProxy::start(Behavior::ConnectTo(address));
    std::env::set_var("HTTPS_PROXY", proxy.url());
    let url = "https://docs.test/a.md?token=visible-to-the-server";
    assert_eq!(fetch(url, options).unwrap(), "# Doc\n");
    assert_eq!(proxy.requests(), ["CONNECT docs.test:443 HTTP/1.1"]);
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

    approved.set_route(&Url::parse(&url).unwrap(), None);
    assert!(client.get(&url).send().is_ok());
}
