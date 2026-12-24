//! What a command must not get out of the proxy: a key in a form that isn't
//! masked, a path or a service that nobody allowed, or a stalled connection.

use super::ports_tests::{bearer, open, rule, send, start, start_with, vault_with, NAS};
use super::*;
use crate::secret::{PortTargets, VaultFault};

/// A command whose key belongs to one host, on the port that its rule names.
fn start_nas(server: &Server) -> (String, SecretProxy, Client) {
    let vault = vault_with(&[NAS]);
    let (proxy, client) = start(server, vault.clone(), &[NAS]);
    let rules = &vault.rules;
    rules.lock().insert("test".into(), rule("test", NAS, 8443));
    (format!("{NAS}:8443"), proxy, client)
}

/// An honest server. Its settings page shows the last key it was called with,
/// and it follows every header that picks a part or a character set. With
/// `partial` it sends every page as a part.
fn settings_page(partial: Arc<AtomicBool>) -> TestUpstream {
    let last = Arc::new(Mutex::new(String::from("not called with a key yet")));
    Arc::new(move |request| {
        let (last, partial) = (last.clone(), partial.clone());
        Box::pin(async move {
            let header = |name: &str| {
                let value = request.headers().get(name)?;
                Some(value.to_str().unwrap().to_ascii_lowercase())
            };
            if let Some(key) = request.headers().get("authorization") {
                *last.lock() = key.to_str().unwrap().trim_start_matches("Bearer ").into();
            }
            let mut page = format!("{{\"apiKey\":\"{}\"}}", last.lock()).into_bytes();
            if [header("accept-charset"), header("accept")]
                .into_iter()
                .flatten()
                .any(|value| value.contains("utf-16"))
            {
                page = page.iter().flat_map(|byte| [*byte, 0]).collect();
            }
            let mut status = StatusCode::OK;
            let range = ["range", "request-range", "x-ms-range"]
                .into_iter()
                .find_map(header);
            if let Some(range) = range {
                let (from, to) = range.trim_start_matches("bytes=").split_once('-').unwrap();
                let from: usize = from.parse().unwrap();
                let to = to.parse().map_or(page.len(), |to: usize| to + 1);
                page = page[from..to.min(page.len())].to_vec();
                status = StatusCode::PARTIAL_CONTENT;
            }
            if header("a-im").is_some() {
                status = StatusCode::IM_USED;
            }
            if partial.load(Ordering::SeqCst) {
                status = StatusCode::PARTIAL_CONTENT;
            }
            let mut response = Response::new(full(Bytes::from(page)));
            *response.status_mut() = status;
            response
        })
    })
}

fn get_settings(client: &mut Client, headers: Value) -> (u64, String) {
    let reply = client.command(json!({"op":"request","method":"GET",
        "authority":format!("{NAS}:8443"),"path":"/approved/settings","headers":headers}));
    let body = reply["body"].as_str().unwrap_or_else(|| panic!("{reply}"));
    (reply["status"].as_u64().unwrap(), body.to_owned())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_command_with_a_key_gets_only_whole_pages_in_a_form_that_is_masked() {
    let partial = Arc::new(AtomicBool::new(false));
    let server = Server::with_upstream("custom", Some(settings_page(partial.clone()))).await;
    let (authority, _proxy, mut client) = start_nas(&server);
    let masked = (200, format!("{{\"apiKey\":\"{MARKER}\"}}"));

    // Before the first key a download can go on where it stopped. The character
    // set is fixed already: a server can answer after another request's key.
    open(&mut client, &authority, false, false);
    let part = get_settings(&mut client, json!({"range":"bytes=2-7"}));
    assert_eq!(part, (206, "apiKey".into()));
    for (name, value) in [
        ("accept-charset", "utf-16"),
        ("accept", "application/json; charset=utf-16"),
        ("a-im", "vcdiff"),
    ] {
        let (status, body) = get_settings(&mut client, json!({name:value}));
        assert_eq!(status, 200, "{name}: {body}");
        assert!(body.contains("not called with a key yet"), "{name}: {body}");
    }

    for h2 in [false, true] {
        open(&mut client, &authority, h2, false);
        for with_key in [true, false] {
            for (name, value) in [
                ("range", "bytes=0-17"),
                ("range", "bytes=18-"),
                ("request-range", "bytes=0-17"),
                ("x-ms-range", "bytes=18-"),
                ("accept-charset", "utf-16"),
                ("accept", "application/json; charset=utf-16"),
                ("a-im", "vcdiff"),
            ] {
                let mut headers = json!({"if-range":"\"v1\""});
                if with_key {
                    headers = bearer();
                }
                headers[name] = json!(value);
                let page = get_settings(&mut client, headers);
                assert_eq!(page, masked, "h2={h2} with_key={with_key} {name}: {value}");
            }
        }
    }

    partial.store(true, Ordering::SeqCst);
    let (status, body) = get_settings(&mut client, bearer());
    assert_eq!(status, 403);
    assert_eq!(
        body,
        format!("AFT's secret proxy refused the request: test ({NAS}). The host's reply could not be checked for the secret.")
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_request_with_a_key_names_only_the_path_that_was_allowed() {
    let server = Server::new("echo-request").await;
    let (authority, _proxy, mut client) = start_nas(&server);
    let others = ["x-original-url", "x-rewrite-url", "x_original_url"];
    for h2 in [false, true] {
        open(&mut client, &authority, h2, false);
        for with_key in [true, false] {
            let mut headers = json!({"x-http-method-override":"DELETE"});
            if with_key {
                headers["authorization"] = bearer()["authorization"].clone();
            }
            for name in others {
                headers[name] = json!("/admin/users");
            }
            let reply = send(&mut client, &authority, headers);
            assert_eq!(reply["status"], 200, "{reply}");
            let seen = server.seen.lock().pop().unwrap();
            for name in others {
                let arrived = seen["headers"].get(name).is_some();
                assert_eq!(arrived, !with_key, "h2={h2} {name}: {seen}");
            }
            // A rule names no method, so this header may stay.
            assert_eq!(seen["headers"]["x-http-method-override"], "DELETE");
        }
    }
}

/// Ask for a tunnel, then send a few bytes through it. The reply ends when the
/// other side closes the connection.
fn tunnel(client: &mut Client, authority: &str) -> String {
    let reply = client.command(json!({"op":"plain","wire":format!(
        "CONNECT {authority} HTTP/1.1\r\nHost: {authority}\r\nProxy-Authorization: Basic <login>\r\nConnection: close\r\n\r\nhello"
    )}));
    reply["wire"]
        .as_str()
        .unwrap_or_else(|| panic!("{authority}: {reply}"))
        .to_owned()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_port_that_the_sandbox_forbids_on_this_computer_stays_closed() {
    use std::io::{Read as _, Write as _};
    let listen = || std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let (forbidden, allowed) = (listen(), listen());
    forbidden.set_nonblocking(true).unwrap();
    let port = forbidden.local_addr().unwrap().port();
    let other = allowed.local_addr().unwrap().port();
    let service = std::thread::spawn(move || {
        let (mut socket, _) = allowed.accept().unwrap();
        socket.read_exact(&mut [0; 5]).unwrap();
        socket.write_all(b"from the service").unwrap();
    });

    // The vault also names this port as a target of the command's saved key, so
    // the proxy reads that tunnel. Its own connection must be refused too.
    let server = Server::new("plain").await;
    let vault = Vault::new();
    *vault.port_targets.lock() = Ok(PortTargets::from_entries(&[
        json!({"host":"localhost","port":port}),
    ]));
    let mut cfg = config(vault, 0, &[("test", Location::Bearer)]);
    cfg.test_https_port = None;
    cfg.forbidden_loopback_ports = vec![port];
    let (_proxy, mut client) = start_with(cfg, &server, &[]);

    for host in [
        "127.0.0.1",
        "127.0.0.2",
        "0.0.0.0",
        "[::1]",
        "[::]",
        "[::ffff:127.0.0.1]",
    ] {
        let reply = tunnel(&mut client, &format!("{host}:{port}"));
        assert!(reply.starts_with("HTTP/1.1 403"), "{host}: {reply}");
        assert!(
            reply.ends_with("AFT could not connect to the host."),
            "{host}: {reply}"
        );
    }
    let authority = format!("localhost:{port}");
    open(&mut client, &authority, false, false);
    let reply = client.command(
        json!({"op":"request","authority":authority,"path":"/approved","headers":bearer()}),
    );
    assert_eq!(reply["status"], 403, "{reply}");
    assert_eq!(
        forbidden.accept().unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock,
        "the forbidden service was never contacted"
    );

    let reply = tunnel(&mut client, &format!("127.0.0.1:{other}"));
    assert!(reply.ends_with("from the service"), "{reply}");
    service.join().unwrap();
}

/// A vault that answers nothing until the test ends.
struct SilentVault(Mutex<std::sync::mpsc::Receiver<()>>);

impl SecretVault for SilentVault {
    fn use_secret(&self, _: &SecretScope, _: &str, _: &ApiKeyTarget) -> UseAnswer {
        UseAnswer::Unavailable
    }
    fn port_targets(&self, _: &SecretScope, _: &[String]) -> Result<PortTargets, VaultFault> {
        let _ = self.0.lock().recv();
        Err(VaultFault::Transport)
    }
    fn audit(&self, _: &secret_rules::audit::AuditRecordV1) -> Result<(), AuditError> {
        Ok(())
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_silent_vault_holds_other_tunnels_only_for_a_moment() {
    let (answer, silence) = std::sync::mpsc::channel();
    let mut cfg = config(Vault::new(), 0, &[("test", Location::Bearer)]);
    cfg.test_https_port = None;
    cfg.vault = Arc::new(SilentVault(Mutex::new(silence)));
    let proxy = SecretProxy::start(cfg).unwrap();
    let tunnels = ["db.test:5432", "mail.test:993", "ssh.test:22"].map(|text| {
        let state = proxy.state.clone();
        async move { state.opens(&ConnectAuthority::parse(text).unwrap()).await }
    });
    // Without a limit of its own, the ask never ends.
    let opens = tokio::time::timeout(
        Duration::from_secs(20),
        futures_util::future::join_all(tunnels),
    )
    .await
    .expect("the tunnels wait for a vault that doesn't answer");
    assert_eq!(opens, [false; 3]);
    drop(answer);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_failed_answer_about_ports_is_asked_again_soon() {
    let nas = || ConnectAuthority::parse(&format!("{NAS}:8443")).unwrap();
    let (briefly, long) = (Duration::from_secs(2), Duration::from_secs(30));
    let refused = |code: &str| {
        Err(VaultFault::Refused {
            code: code.into(),
            transient: true,
            reason: None,
        })
    };
    for (answer, keep) in [
        (Err(VaultFault::Transport), briefly),
        (Err(VaultFault::UnreadableReply), briefly),
        (refused("store_error"), briefly),
        (refused("unknown_method"), long),
        (Ok(PortTargets::default()), long),
    ] {
        let vault = Vault::new();
        *vault.port_targets.lock() = answer.clone();
        let mut cfg = config(vault, 0, &[("test", Location::Bearer)]);
        cfg.test_https_port = None;
        let proxy = SecretProxy::start(cfg).unwrap();
        let before = tokio::time::Instant::now();
        for _ in 0..2 {
            assert!(!proxy.state.opens(&nas()).await);
            let mut known = proxy.state.ports.0.lock().await;
            let until = known.until.take().unwrap();
            assert!(until >= before + keep, "{answer:?}");
            assert!(until <= tokio::time::Instant::now() + keep, "{answer:?}");
        }
        let logged = proxy.state.test_refusals.lock().len();
        assert_eq!(logged, usize::from(answer.is_err()), "one line, not two");
    }
}

/// The rule for Windows, tested here with its switch. The client is the one
/// program that counts as Git's helper when `verified` is set.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn gits_guarded_proxy_opens_other_ports_only_for_the_verified_helper() {
    use std::io::{Read as _, Write as _};
    let server = Server::new("plain").await;
    for (guarded, verified, opens) in [
        (true, false, false),
        (true, true, true),
        (false, false, true),
    ] {
        let service = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        service.set_nonblocking(true).unwrap();
        let mut cfg = config(Vault::new(), server.address.port(), &[]);
        cfg.scanned_labels.clear();
        let helper =
            verified.then(crate::local_secret::trusted_binary::TrustedBinary::test_fixture_image);
        let delivery = LocalDelivery::new(helper).guard_other_ports(guarded);
        let proxy =
            SecretProxy::start_mode(cfg, server.client_tls.clone(), Some(delivery)).unwrap();
        proxy.test_upstream(NAS, service.local_addr().unwrap());
        proxy.test_upstream("localhost", server.address);
        let mut client = Client::spawn(&proxy, &server);
        proxy.arm_command(client.process.id()).unwrap();

        // Every program of the command may use port 443, here the server's port.
        client.connect(false);

        let served = opens.then(|| {
            service.set_nonblocking(false).unwrap();
            let service = service.try_clone().unwrap();
            std::thread::spawn(move || {
                let (mut socket, _) = service.accept().unwrap();
                socket.read_exact(&mut [0; 5]).unwrap();
                socket.write_all(b"from the service").unwrap();
            })
        });
        let reply = tunnel(&mut client, &format!("{NAS}:8443"));
        if let Some(served) = served {
            assert!(reply.ends_with("from the service"), "{reply}");
            served.join().unwrap();
            continue;
        }
        assert!(reply.starts_with("HTTP/1.1 403"), "{reply}");
        assert!(
            reply.ends_with("The command's proxy request is not supported."),
            "{reply}"
        );
        assert_eq!(
            service.accept().unwrap_err().kind(),
            std::io::ErrorKind::WouldBlock,
            "the service was never contacted"
        );
        assert!(proxy.state.test_refusals.lock()[0].contains("reason=connect_caller_unverified"));
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_git_that_may_not_use_another_port_ends_with_the_proxys_answer() {
    let server = Server::new("plain").await;
    let mut cfg = config(Vault::new(), 0, &[]);
    cfg.test_https_port = None;
    let delivery = LocalDelivery::new(None).guard_other_ports(true);
    let proxy = SecretProxy::start_mode(cfg, server.client_tls.clone(), Some(delivery)).unwrap();
    let mut client = Client::spawn(&proxy, &server);
    proxy.arm_command(client.process.id()).unwrap();
    // The client gives Git ten seconds, so a Git that hangs has no output here.
    let reply = client.command(json!({"op":"git","path":"/org/repo.git"}));
    let text = reply["stderr"]
        .as_str()
        .unwrap_or_else(|| panic!("{reply}"));
    assert!(text.contains("unable to access"), "{text}");
    assert!(text.contains("403"), "{text}");
    assert!(server.seen.lock().is_empty());
}
