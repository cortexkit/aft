use super::*;

fn launch(server: &Server, vault: Arc<Vault>) -> (SecretProxy, Client) {
    let proxy = SecretProxy::start_with_tls(
        config(vault, server.address.port(), &[("test", Location::Bearer)]),
        server.client_tls.clone(),
    )
    .unwrap();
    let client = Client::spawn(&proxy, server);
    proxy.arm_command(client.process.id()).unwrap();
    (proxy, client)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn audit_host_authority() {
    let server = Server::new("echo-request-h1").await;
    let (proxy, mut client) = launch(&server, Vault::new());
    let authority = format!("localhost:{}", server.address.port());
    assert_eq!(
        client.command(json!({"op":"connect","raw":true}))["ok"],
        true
    );
    let wire = format!("GET /approved HTTP/1.1\r\nHost: {authority}\r\nConnection: host, close\r\nAuthorization: Bearer {MARKER}\r\n\r\n");
    client.command(json!({"op":"raw","wire":wire}));
    assert_eq!(
        server.seen.lock()[0]["headers"]["host"],
        authority,
        "client-nominated hop header deleted the routing authority"
    );
    client.connect(true);
    let reply = client.command(json!({"op":"request","omit_host":true,"path":"/approved","headers":{"authorization":format!("Bearer {MARKER}")}}));
    assert_eq!(reply["status"], 200, "{reply}");
    assert_eq!(server.seen.lock()[1]["headers"]["host"], authority);
    drop(proxy);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn audit_transfer_coding() {
    let server = Server::new("raw-transfer-h1").await;
    let (_proxy, mut client) = launch(&server, Vault::new());
    client.connect(false);
    let reply = client.request(
        "/approved",
        json!({"authorization":format!("Bearer {MARKER}")}),
        "",
    );
    if reply["status"] == 403 || reply["error"] == true {
        return;
    }
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(reply["bytes"].as_str().unwrap())
        .unwrap();
    let mut decoder = async_compression::tokio::bufread::GzipDecoder::new(bytes.as_slice());
    let mut decoded = Vec::new();
    if decoder.read_to_end(&mut decoded).await.is_ok() {
        assert!(
            !decoded.windows(K1.len()).any(|w| w == K1),
            "encoded transfer body escaped the scrubber"
        );
    }
    assert!(!bytes.windows(K1.len()).any(|w| w == K1));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn audit_expiry_revocation_at_send() {
    let server = Server::new("delay-h1").await;
    let vault = Vault::new();
    let cfg = config(
        vault.clone(),
        server.address.port(),
        &[("test", Location::Bearer)],
    );
    let proxy = SecretProxy::start_with_tls(cfg, server.client_tls.clone()).unwrap();
    let mut client = Client::spawn(&proxy, &server);
    proxy.arm_command(client.process.id()).unwrap();
    client.connect(false);
    let worker = std::thread::spawn(move || {
        let reply = client.request(
            "/approved",
            json!({"authorization":format!("Bearer {MARKER}")}),
            "",
        );
        (reply, client)
    });
    tokio::time::timeout(Duration::from_secs(5), server.handshake_seen.notified())
        .await
        .unwrap();
    assert_eq!(
        vault.calls.load(Ordering::SeqCst),
        0,
        "do not release material before the verified handshake finishes"
    );
    vault.denied.store(true, Ordering::SeqCst);
    server.tls_release.notify_one();
    let (reply, mut client) = worker.join().unwrap();
    assert_eq!(
        reply["status"], 403,
        "a denial during the handshake must prevent credential dispatch"
    );
    server.tls_release.notify_one();
    assert_eq!(
        client.request(
            "/approved",
            json!({"authorization":format!("Bearer {MARKER}")}),
            ""
        )["status"],
        403
    );
    assert_eq!(server.seen.lock().len(), 0);
    assert_eq!(
        vault.calls.load(Ordering::SeqCst),
        2,
        "a later request must reach the vault again"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn audit_peer_generation() {
    let server = Server::new("plain").await;
    let vault = Vault::new();
    let (proxy, mut client) = launch(&server, vault.clone());
    proxy
        .state
        .test_identity_generation
        .store(1, Ordering::SeqCst);
    assert_eq!(
        client.command(json!({"op":"connect"}))["error"],
        true,
        "a recycled session generation inherited the token"
    );
    assert_eq!(vault.calls.load(Ordering::SeqCst), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn audit_resource_limits() {
    assert_eq!(
        request::body_buffer(true).capacity(),
        0,
        "JSON reserved its full budget before any body bytes arrived"
    );
    let server = Server::new("plain").await;
    let (proxy, mut client) = launch(&server, Vault::new());
    assert_eq!(
        client.command(json!({"op":"cap_connections"}))["accepted"],
        16
    );
    drop(client);
    drop(proxy);
    let server = Server::new("hold").await;
    let (proxy, mut client) = launch(&server, Vault::new());
    client.connect(true);
    let reply = client.command(json!({"op":"many"}));
    let statuses = reply["statuses"]
        .as_array()
        .expect("bounded streams completed");
    assert_eq!(statuses.iter().filter(|v| **v == 200).count(), 32);
    assert_eq!(statuses.iter().filter(|v| **v == 403).count(), 4);
    drop(client);
    drop(proxy);
    let server = Server::new("plain").await;
    let (proxy, mut client) = launch(&server, Vault::new());
    proxy
        .state
        .test_idle_timeout_ms
        .store(500, Ordering::SeqCst);
    assert_eq!(
        client.command(json!({"op":"connect","raw":true}))["ok"],
        true
    );
    assert_eq!(client.command(json!({"op":"idle"}))["closed"], true);
    for index in 0..32 {
        proxy
            .state
            .install("test", format!("bounded-secret-{index:04}").as_bytes())
            .unwrap();
    }
    assert!(proxy.state.install("test", b"bounded-secret-0032").is_err());
    assert_eq!(proxy.state.patterns.lock().len(), 32);
}

#[test]
fn audit_zeroizing_encoding_classification() {
    let mut headers = hyper::HeaderMap::new();
    headers.insert("content-encoding", HeaderValue::from_bytes(K1).unwrap());
    let (result, bytes) =
        aft_base::test_allocations::count_bytes(|| response::content_codings(&headers));
    assert!(result.is_err());
    assert_eq!(
        bytes, 0,
        "unsupported content coding was copied into allocated storage"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn audit_request_decisions() {
    let server = Server::new("plain").await;
    let vault = Vault::new();
    let (_proxy, mut client) = launch(&server, vault.clone());
    client.connect(false);
    let bearer = json!({"authorization":format!("Bearer {MARKER}")});
    let note = format!(r#"{{"note":"{MARKER}"}}"#);
    let json_body = json!({"content-type":"application/json"});
    for (path, headers, body, status) in [
        ("/approved", bearer.clone(), "", 200),
        ("/outside", json_body, note.as_str(), 200),
        ("/outside", bearer, "", 403),
    ] {
        assert_eq!(client.request(path, headers, body)["status"], status);
    }
    vault.denied.store(true, Ordering::SeqCst);
    assert_eq!(
        client.request(
            "/approved",
            json!({"authorization":format!("Bearer {MARKER}")}),
            ""
        )["status"],
        403
    );
    let records = vault.audits.lock();
    assert_eq!(
        records.len(),
        4,
        "each request must emit exactly one decision"
    );
    for (record, decision) in records
        .iter()
        .zip(["substituted", "literal", "refused", "refused"])
    {
        let line = record.to_json_line_with_keys(&[K1]).unwrap();
        let value: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(value["decision"], decision);
        assert_eq!(value["host"], "localhost");
        assert_eq!(value["port"], server.address.port());
        assert_eq!(value["origin"], "test-task");
        assert!(!line.contains(std::str::from_utf8(K1).unwrap()));
        assert_eq!(value["scope"]["ref"], "head");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn audit_raw_parser_cases() {
    let server = Server::new("echo-request-h1").await;
    let (_proxy, mut client) = launch(&server, Vault::new());
    let authority = format!("localhost:{}", server.address.port());
    let cases = [
        (
            "Content-Length: 0\r\nContent-Length: 4\r\n".to_owned(),
            true,
        ),
        (
            "Content-Length: 0\r\nTransfer-Encoding: chunked\r\nConnection: host\r\n".to_owned(),
            false,
        ),
        ("Host: other.invalid\r\n".to_owned(), true),
        (format!("Host: {authority}\r\n"), true),
        ("X-Note: one\r\n folded\r\n".to_owned(), false),
        ("X-Note : value\r\n".to_owned(), false),
    ];
    for (fields, must_refuse) in cases {
        assert_eq!(
            client.command(json!({"op":"connect","raw":true}))["ok"],
            true
        );
        let body = if fields.contains("Transfer-Encoding") {
            "0\r\n\r\n"
        } else {
            ""
        };
        let wire=format!("POST /approved HTTP/1.1\r\nHost: {authority}\r\n{fields}Authorization: Bearer {MARKER}\r\nConnection: close\r\n\r\n{body}");
        let before = server.seen.lock().len();
        client.command(json!({"op":"raw","wire":wire}));
        if must_refuse {
            assert_eq!(
                server.seen.lock().len(),
                before,
                "ambiguous raw headers reached upstream"
            );
        }
        for seen in server.seen.lock().iter() {
            assert_eq!(
                seen["headers"]["host"], authority,
                "parser normalization lost the bound virtual host"
            );
            assert!(
                !(seen["headers"].get("content-length").is_some()
                    && seen["headers"].get("transfer-encoding").is_some())
            );
            assert_eq!(seen["body"], "");
        }
    }
    assert_eq!(
        client.command(json!({"op":"connect","raw":true}))["ok"],
        true
    );
    let before = server.seen.lock().len();
    client.command(json!({"op":"raw","wire":format!("POST /approved HTTP/1.1\r\nHost: {authority}\r\nAuthorization: Bearer {MARKER}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")}));
    assert_eq!(
        server.seen.lock().len(),
        before + 1,
        "positive raw control did not reach the fixture"
    );
    client.connect(true);
    let before = server.seen.lock().len();
    for (uri, host) in [
        ("other.invalid", authority.as_str()),
        (authority.as_str(), "other.invalid"),
    ] {
        let reply=client.command(json!({"op":"request","authority":uri,"host_override":host,"path":"/approved","headers":{"authorization":format!("Bearer {MARKER}")}}));
        assert_eq!(reply["status"], 403);
        assert_eq!(server.seen.lock().len(), before);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn audit_unscanned_header_refusal() {
    let server = Server::new("plain").await;
    let vault = Vault::new();
    let (_proxy, mut client) = launch(&server, vault.clone());
    client.connect(false);
    let reply = client.request(
        "/approved",
        json!({"authorization":"Bearer {{ck-secret:new}}"}),
        "",
    );
    assert_eq!(reply["status"], 403);
    assert_eq!(
        reply["body"],
        "AFT's secret proxy refused the request: new (localhost). This secret was not named in the command when it started."
    );
    assert_eq!(vault.calls.load(Ordering::SeqCst), 0);
    assert!(server.seen.lock().is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn audit_ipv6_literal() {
    let server = Server::new("ipv6-h1").await;
    let vault = Vault::new();
    let cfg = config(
        vault.clone(),
        server.address.port(),
        &[("test", Location::Bearer)],
    );
    vault.rules.lock().get_mut("test").unwrap().host = "[::1]".into();
    let proxy = SecretProxy::start_with_tls(cfg, server.client_tls.clone()).unwrap();
    let mut client = Client::spawn(&proxy, &server);
    proxy.arm_command(client.process.id()).unwrap();
    let authority = server.address.to_string();
    assert_eq!(
        client.command(json!({"op":"connect","authority":authority}))["ok"],
        true,
        "IPv6 CONNECT failed before inner TLS"
    );
    let reply=client.command(json!({"op":"request","authority":authority,"path":"/approved","headers":{"authorization":format!("Bearer {MARKER}")}}));
    assert_eq!(reply["status"], 200, "{reply}");
    assert_eq!(vault.calls.load(Ordering::SeqCst), 1);
    assert_eq!(
        server.seen.lock()[0]["headers"]["authorization"],
        "Bearer test-key-12345678"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn audit_stop_during_material() {
    let server = Server::new("plain").await;
    let vault = Vault::new();
    vault.block_material.store(true, Ordering::Release);
    let (mut proxy, mut client) = launch(&server, vault.clone());
    client.connect(false);
    let state = proxy.state.clone();
    let request = std::thread::spawn(move || {
        let reply = client.request(
            "/approved",
            json!({"authorization":format!("Bearer {MARKER}")}),
            "",
        );
        (reply, client)
    });
    tokio::time::timeout(Duration::from_secs(30), vault.material_entered.notified())
        .await
        .unwrap();
    let stopped = std::thread::spawn(move || {
        proxy.stop();
        proxy
    });
    // Material stays blocked until after this window, so a stop that waited
    // for it could never latch inside the window however long it is; the
    // generous bound only keeps a loaded runner from failing a correct stop.
    let latched = tokio::time::timeout(Duration::from_secs(15), async {
        while !state.stopped.load(Ordering::Acquire) {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .is_ok();
    *vault.material_released.lock().unwrap() = true;
    vault.release_material.notify_all();
    let _proxy = stopped.join().unwrap();
    let (_reply, _client) = request.join().unwrap();
    assert!(
        latched,
        "stop waited for material before revoking dispatch permission"
    );
    assert!(server.seen.lock().is_empty());
    assert_eq!(vault.calls.load(Ordering::SeqCst), 1);
}
