use super::*;
use crate::test_proxy::{alone, Behavior, TestProxy, REFUSES, WANTS_SIGN_IN};
use cortexkit_tls::proxy::ProxyErrorCode;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener};
use std::sync::atomic::{AtomicUsize, Ordering};

const LIMIT: Duration = Duration::from_secs(5);

/// A web server that answers every request with `hello`, and counts its connections.
fn server() -> (SocketAddr, Arc<AtomicUsize>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let connections = Arc::new(AtomicUsize::new(0));
    let count = connections.clone();
    std::thread::spawn(move || {
        for mut stream in listener.incoming().flatten() {
            count.fetch_add(1, Ordering::SeqCst);
            std::thread::spawn(move || {
                let mut buffer = [0; 4096];
                let _ = stream.read(&mut buffer);
                let _ = stream.write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\nConnection: close\r\n\r\nhello",
                );
            });
        }
    });
    (address, connections)
}

fn client() -> reqwest::blocking::Client {
    reqwest::blocking::Client::builder()
        .proxy(for_reqwest())
        .retry(reqwest::retry::never())
        .timeout(LIMIT)
        .use_preconfigured_tls(crate::platform_tls::client_config().unwrap())
        .build()
        .unwrap()
}

/// Loopback, where nothing listens: the socket is dropped before the test connects.
fn closed_port() -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.local_addr().unwrap()
}

#[test]
fn a_client_takes_the_proxy_and_goes_direct_where_the_rules_say_so() {
    if !alone(
        "outbound_proxy::tests::a_client_takes_the_proxy_and_goes_direct_where_the_rules_say_so",
    ) {
        return;
    }
    let (address, connections) = server();
    let proxy = TestProxy::start(Behavior::ConnectTo(address));
    let client = client();
    let text = |url: String| client.get(url).send().and_then(|answer| answer.text());

    // The client was built before the variable was there: it asks for each connection.
    std::env::set_var("ALL_PROXY", proxy.url());
    assert_eq!(text("http://server.test/page".into()).unwrap(), "hello");
    assert_eq!(proxy.requests(), ["GET http://server.test/page HTTP/1.1"]);

    // This computer never goes through a proxy.
    assert_eq!(text(format!("http://{address}/")).unwrap(), "hello");
    assert_eq!(
        text(format!("http://localhost:{}/", address.port())).unwrap(),
        "hello"
    );
    assert_eq!(proxy.connections(), 1);
    assert_eq!(connections.load(Ordering::SeqCst), 3);

    // Without the proxy the name can't be found.
    std::env::set_var("NO_PROXY", "server.test");
    assert!(text("http://server.test/".into()).is_err());
    assert_eq!(proxy.connections(), 1);
}

#[test]
fn a_client_never_goes_around_a_proxy_that_fails() {
    if !alone("outbound_proxy::tests::a_client_never_goes_around_a_proxy_that_fails") {
        return;
    }
    let (address, connections) = server();
    // The server can be reached under this name without the proxy.
    let client = reqwest::blocking::Client::builder()
        .proxy(for_reqwest())
        .resolve("server.test", address)
        .timeout(Duration::from_secs(2))
        .use_preconfigured_tls(crate::platform_tls::client_config().unwrap())
        .build()
        .unwrap();
    let port = address.port();
    let silent = TestProxy::start(Behavior::Silent);
    for setting in [
        format!("http://{}", closed_port()),
        silent.url(),
        TestProxy::start(WANTS_SIGN_IN).url(),
        TestProxy::start(REFUSES).url(),
        // Addresses that can't be read, or of a kind that isn't supported.
        "http://10.0.0.999:8080".into(),
        "http://proxy.test:port".into(),
        "socks4://127.0.0.1:1080".into(),
        // Odd signs in a name or password mustn't make the address unreadable either.
        format!("http://:secret@{}", closed_port()),
        format!(r#"http://na me:p"a|s\w^{{o}}`r<d>%ü@{}"#, closed_port()),
    ] {
        std::env::set_var("HTTPS_PROXY", &setting);
        let result = client.get(format!("https://server.test:{port}/")).send();
        assert!(result.is_err(), "{setting}");
    }
    assert_eq!(silent.connections(), 1);
    assert_eq!(connections.load(Ordering::SeqCst), 0);
}

#[test]
fn a_sentence_names_an_unreachable_proxy_without_its_password() {
    if !alone("outbound_proxy::tests::a_sentence_names_an_unreachable_proxy_without_its_password") {
        return;
    }
    let closed = closed_port();
    let setting = format!("http://name:pass%40word@{closed}");
    std::env::set_var("ALL_PROXY", &setting);
    for url in ["http://server.test/", "https://server.test/"] {
        let url = Url::parse(url).unwrap();
        let proxy = for_url(&url).unwrap();
        assert_eq!(address(&proxy).as_str(), format!("{setting}/"));
        let error = client().get(url.clone()).send().unwrap_err();
        assert_eq!(
            unreachable_sentence(&error, &url, &proxy).unwrap(),
            format!("The proxy http://{closed} from the environment variables didn't answer.")
        );
        let chain = format!("{error:?} {proxy:?}");
        assert!(!chain.contains("word"), "{chain}");
    }
    // The proxy answered, so the sentence would be wrong.
    std::env::set_var("ALL_PROXY", TestProxy::start(REFUSES).url());
    let url = Url::parse("https://server.test/").unwrap();
    let error = client().get(url.clone()).send().unwrap_err();
    assert_eq!(
        unreachable_sentence(&error, &url, &for_url(&url).unwrap()),
        None
    );
}

#[test]
fn a_tunnel_leads_to_the_server_and_only_the_proxy_gets_the_sign_in() {
    if !alone(
        "outbound_proxy::tests::a_tunnel_leads_to_the_server_and_only_the_proxy_gets_the_sign_in",
    ) {
        return;
    }
    let (address, _) = server();
    let proxy = TestProxy::start(Behavior::ConnectTo(address));
    std::env::set_var("HTTPS_PROXY", proxy.url_with_sign_in("name", "secret"));
    let chosen = for_target("https", "server.test", 8443).unwrap();

    let mut stream = open_tunnel(&chosen, "server.test", 8443, LIMIT).unwrap();
    stream.write_all(b"GET / HTTP/1.1\r\n\r\n").unwrap();
    let mut answer = String::new();
    stream.read_to_string(&mut answer).unwrap();
    assert!(answer.ends_with("hello"), "{answer}");

    let runtime = tokio::runtime::Runtime::new().unwrap();
    runtime.block_on(async {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let mut stream = open_tunnel_async(chosen, "server.test".into(), 8443, LIMIT)
            .await
            .ok()
            .unwrap();
        stream.write_all(b"GET / HTTP/1.1\r\n\r\n").await.unwrap();
        let mut answer = String::new();
        stream.read_to_string(&mut answer).await.unwrap();
        assert!(answer.ends_with("hello"), "{answer}");
    });
    let line = "CONNECT server.test:8443 HTTP/1.1";
    assert_eq!(proxy.requests(), [line, line]);
    let seen = String::from_utf8(proxy.everything_seen()).unwrap();
    assert_eq!(
        seen.matches("Proxy-Authorization: Basic bmFtZTpzZWNyZXQ=")
            .count(),
        2
    );
}

#[test]
fn a_tunnel_fails_in_time_and_says_why() {
    if !alone("outbound_proxy::tests::a_tunnel_fails_in_time_and_says_why") {
        return;
    }
    let limit = Duration::from_millis(500);
    for (proxy, code) in [
        (TestProxy::start(Behavior::Silent), ProxyErrorCode::NoAnswer),
        (
            TestProxy::start(WANTS_SIGN_IN),
            ProxyErrorCode::SignInRequired,
        ),
        (TestProxy::start(REFUSES), ProxyErrorCode::Refused),
    ] {
        std::env::set_var("HTTPS_PROXY", proxy.url());
        let chosen = for_target("https", "server.test", 443).unwrap();
        let started = Instant::now();
        let error = open_tunnel(&chosen, "server.test", 443, limit).unwrap_err();
        assert_eq!(error.code(), code);
        assert!(started.elapsed() < LIMIT, "{:?}", started.elapsed());
    }
}

/// One byte now and then ends no read timeout.
#[test]
fn a_dripping_proxy_ends_at_the_limit() {
    if !alone("outbound_proxy::tests::a_dripping_proxy_ends_at_the_limit") {
        return;
    }
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    std::thread::spawn(move || {
        let (mut client, _) = listener.accept().unwrap();
        let _ = client.write_all(b"HTTP/1.1 200 OK\r\nX: ");
        while client.write_all(b"x").is_ok() {
            std::thread::sleep(Duration::from_millis(200));
        }
    });
    std::env::set_var("HTTPS_PROXY", format!("http://{address}"));
    let chosen = for_target("https", "server.test", 443).unwrap();
    let started = Instant::now();
    let limit = Duration::from_secs(1);
    assert!(open_tunnel(&chosen, "server.test", 443, limit).is_err());
    assert!(
        started.elapsed() < 3 * limit,
        "a limit of {limit:?} took {:?}",
        started.elapsed()
    );
}

/// `reqwest` connects directly, without a word, if it can't read the address.
#[cfg(unix)]
#[test]
fn no_byte_in_a_name_or_password_makes_a_client_go_direct() {
    use std::os::unix::ffi::OsStringExt;
    if !alone("outbound_proxy::tests::no_byte_in_a_name_or_password_makes_a_client_go_direct") {
        return;
    }
    let (address, connections) = server();
    let client = reqwest::blocking::Client::builder()
        .proxy(for_reqwest())
        .resolve("server.test", address)
        .retry(reqwest::retry::never())
        .use_preconfigured_tls(crate::platform_tls::client_config().unwrap())
        .build()
        .unwrap();
    let closed = closed_port().to_string();
    let mut settings = Vec::new();
    for scheme in ["http", "https", "socks5"] {
        for byte in 1..=255u8 {
            for front in [
                &[byte][..],
                &[b'n', byte, b':', byte],
                &[b'n', b':', b'%', byte],
            ] {
                settings.push([scheme.as_bytes(), b"://", front, b"@", closed.as_bytes()].concat());
            }
        }
    }
    for host in [
        ".", "..", "-", "_", "a..b", "1.2.3", "0x7f.1", "xn--", "[::1", "a%b", "\u{fc}",
    ] {
        settings.push(format!("http://{host}:1").into_bytes());
        settings.push(format!("socks5://{host}:1").into_bytes());
    }
    for setting in &settings {
        std::env::set_var("ALL_PROXY", std::ffi::OsString::from_vec(setting.clone()));
        for scheme in ["http", "https"] {
            let url = format!("{scheme}://server.test:{}/", address.port());
            assert!(
                client.get(url).send().is_err(),
                "{:?}",
                String::from_utf8_lossy(setting)
            );
        }
    }
    assert_eq!(connections.load(Ordering::SeqCst), 0);
}
