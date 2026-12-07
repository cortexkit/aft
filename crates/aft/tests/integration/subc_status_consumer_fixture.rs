fn fleet_consumer_env() -> Vec<EnvVarGuard> {
    vec![
        set_test_env("SUBC_MODULE_ID", "aft"),
        set_test_env("SUBC_LAUNCH_NONCE", "test-launch-nonce"),
    ]
}

fn run_status_consumer_bridge_test<F, Fut>(name: &'static str, driver: F)
where
    F: FnOnce(FakeDaemonInput) -> Fut + Send + 'static,
    Fut: Future<Output = ()> + 'static,
{
    // The Synapse reranker also starts a consumer with catalog.list at bind.
    // Disable it here: the fake daemon cannot tell the two requests apart.
    run_subc_bridge_test_inner(
        name,
        Duration::from_secs(30),
        fleet_consumer_env,
        driver,
        |_, _, _| {},
        true,
        None,
        bridge_dispatch,
        bridge_executor_config(),
        None,
        Some(r#"{"search":{"rerank":{"backend":"off"}}}"#),
        None,
    );
}

async fn accept_status_consumer(
    listener: &TcpListener,
    key: &[u8],
    daemon_id: &[u8; subc_transport::DAEMON_ID_LEN],
) -> (tokio::net::TcpStream, Frame) {
    use std::io::ErrorKind;
    use subc_transport::auth::AuthError;

    loop {
        let (mut stream, _) = tokio::time::timeout(Duration::from_secs(5), listener.accept())
            .await
            .expect("fleet consumer connection timeout")
            .expect("accept consumer");
        match authenticate_server(
            &mut stream,
            key,
            daemon_id,
            FAKE_DAEMON_VERSION,
            Duration::from_secs(5),
        )
        .await
        {
            Ok(_) => {}
            // While the fixture serves the supervision stream, an auxiliary
            // consumer can time out before we answer its queued handshake.
            // Like the real daemon, drop that peer, not the listener or module.
            Err(AuthError::UnexpectedEof { .. }) => continue,
            Err(AuthError::Io { source, .. })
                if matches!(
                    source.kind(),
                    ErrorKind::ConnectionReset
                        | ErrorKind::ConnectionAborted
                        | ErrorKind::BrokenPipe
                        | ErrorKind::UnexpectedEof
                ) =>
            {
                continue;
            }
            Err(error) => panic!("authenticate consumer: {error:?}"),
        }
        let first = read_raw_inventory_frame(&mut stream, "consumer request").await;
        if crate::subc_fake::ckbus_route_refusal(&first).is_some()
            || frame_operation(&first).as_deref() == Some("supervisor.spawn_snapshot")
        {
            tokio::spawn(crate::subc_fake::serve_without_modules(stream, first));
            continue;
        }
        if frame_operation(&first).as_deref() == Some("route.open") {
            // The default-enabled GitHub shim also connects at startup. This
            // daemon has no vault; refuse its manifest route, not the fleet dial.
            let body: Value = serde_json::from_slice(&first.body).expect("manifest route body");
            assert_eq!(first.header.ty, FrameType::Request);
            assert_eq!(first.header.channel, 0);
            assert_eq!(
                body["target"],
                json!({ "kind": "management_surface", "module_id": "claustrum" })
            );
            assert_eq!(
                body["identity"],
                json!({ "harness": "aft-manifest-sync", "session": "daemon" })
            );
            send_channel_zero_error(&mut stream, first.header.corr, "target_unavailable").await;
            continue;
        }
        assert_eq!(frame_operation(&first).as_deref(), Some("catalog.list"));
        return (stream, first);
    }
}

async fn drive_live_holder_without_reader_daemon(input: FakeDaemonInput) {
    let mut stream = open_status_bar_module(&input).await;
    // Queue an abandoned handshake before a tool response can trigger the fleet
    // dial. Keep its read half open so the daemon can write ServerProof, but it
    // will see EOF instead of ClientAuth.
    let _abandoned = queue_abandoned_status_handshake(&input.listener).await;
    assert_eventual_bar(&mut stream, 80_000, 21, "before any holder route").await;

    run_with_status_holder(
        &input,
        false,
        stream,
        |mut stream, mut publishes| async move {
            probe_status_publish(&mut stream, &mut publishes, 81_000, 21, |_| {})
                .await
                .ack(None)
                .await;

            // The route to the holder is live, but nothing reads the scope.
            assert_eventual_bar(
                &mut stream,
                82_000,
                22,
                "live holder route without a reader",
            )
            .await;
            stream
        },
    )
    .await;
}

async fn queue_abandoned_status_handshake(listener: &TcpListener) -> tokio::net::TcpStream {
    use subc_transport::auth::{ClientHello, DEFAULT_CLIENT_ROLE, NONCE_LEN};
    use tokio::io::AsyncWriteExt;

    let mut client = tokio::net::TcpStream::connect(listener.local_addr().expect("daemon addr"))
        .await
        .expect("connect abandoned client");
    let hello = serde_json::to_vec(&ClientHello {
        client_nonce: [0; NONCE_LEN],
        role: DEFAULT_CLIENT_ROLE.to_string(),
    })
    .expect("encode ClientHello");
    client
        .write_u32_le(u32::try_from(hello.len()).expect("auth message length"))
        .await
        .expect("write ClientHello length");
    client.write_all(&hello).await.expect("write ClientHello");
    client.shutdown().await.expect("abandon before ClientAuth");
    client
}

async fn drive_recent_reader_daemon(input: FakeDaemonInput) {
    let mut stream = open_status_bar_module(&input).await;
    assert_eventual_bar(&mut stream, 80_000, 21, "before any holder route").await;

    // Let discovery discard the initial publication before the holder appears.
    // Catalog polling alone won't publish again; a later tool result has to do it.
    run_with_status_holder(
        &input,
        true,
        stream,
        |mut stream, mut publishes| async move {
            probe_status_publish(&mut stream, &mut publishes, 81_000, 21, |_| {})
                .await
                .ack(Some(1_000))
                .await;

            let text = agent_text_after_counts(&mut stream, 82, 22).await;
            assert_no_bar(&text, "a reader read the scope 1 s before the ack");
            stream
        },
    )
    .await;
}

async fn drive_reader_goes_stale_daemon(input: FakeDaemonInput) {
    let mut stream = open_status_bar_module(&input).await;
    assert_eventual_bar(&mut stream, 80_000, 21, "before any holder route").await;

    run_with_status_holder(
        &input,
        false,
        stream,
        |mut stream, mut publishes| async move {
            let fresh = probe_status_publish(&mut stream, &mut publishes, 81_000, 21, |_| {}).await;
            // Receipt is later than admission, so this deadline allows the full
            // per-scope publish cadence to pass after the first publish was admitted.
            let next_publish_at = fresh.received_at + Duration::from_millis(2_500);
            fresh.ack(Some(1_000)).await;

            tokio::time::sleep_until(next_publish_at).await;
            // Check a T22 response while the holder is still reporting a fresh
            // reader, even if a publication was already in flight.
            let text = agent_text_after_counts(&mut stream, 82, 22).await;
            assert_no_bar(&text, "decided on the last fresh ack");
            let stale = probe_status_publish(&mut stream, &mut publishes, 82_000, 22, |text| {
                assert_no_bar(text, "decided on the last fresh ack");
            })
            .await;
            stale.ack(Some(15_000)).await;

            // Counts are unchanged since the hidden result, yet the agent never saw T22.
            assert_eventual_bar(&mut stream, 83_000, 22, "reader stale past the window").await;
            stream
        },
    )
    .await;
}

/// A tool response can arrive without a publication if diagnostics are busy
/// or the scope was published too recently.
async fn probe_status_publish(
    stream: &mut tokio::net::TcpStream,
    publishes: &mut mpsc::Receiver<PendingStatusPublish>,
    mut corr: u64,
    todos: u64,
    check_text: impl Fn(&str),
) -> PendingStatusPublish {
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            tokio::select! {
                biased;
                publish = publishes.recv() => return publish.expect("status holder stopped"),
                _ = tokio::time::sleep(Duration::from_millis(100)) => {}
            }
            // Finish reading the terminal response even if its publish arrives
            // first. The holder waits for us before sending the new reader age.
            check_text(&agent_text_after_counts(stream, corr, todos).await);
            corr += 1;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("tool results with T{todos} did not produce status.publish"))
}

async fn run_with_status_holder<F, Fut>(
    input: &FakeDaemonInput,
    initially_missing: bool,
    stream: tokio::net::TcpStream,
    driver: F,
) where
    F: FnOnce(tokio::net::TcpStream, mpsc::Receiver<PendingStatusPublish>) -> Fut,
    Fut: Future<Output = tokio::net::TcpStream>,
{
    let mut holder = FakeStatusHolder::accept(input, initially_missing).await;
    let (tx, rx) = mpsc::channel(1);
    let mut stream = tokio::select! {
        biased;
        stream = driver(stream, rx) => stream,
        () = holder.serve(tx) => unreachable!("status holder stopped before the driver"),
    };
    send_connection_goodbye(&mut stream).await;
}

struct PendingStatusPublish {
    received_at: tokio::time::Instant,
    read_age: tokio::sync::oneshot::Sender<Option<u64>>,
    processed: tokio::sync::oneshot::Receiver<()>,
}

impl PendingStatusPublish {
    /// `read_ago_ms` describes the age of the scope's last `status.line` read.
    /// `None` represents a scope nobody has read.
    async fn ack(self, read_ago_ms: Option<u64>) {
        self.read_age.send(read_ago_ms).expect("send publish ack");
        self.processed.await.expect("module processed publish ack");
    }
}

/// A fleet status holder (`prefrontal`) on the module's consumer connection.
struct FakeStatusHolder {
    stream: tokio::net::TcpStream,
    scope: String,
}

impl FakeStatusHolder {
    async fn accept(input: &FakeDaemonInput, initially_missing: bool) -> Self {
        let (mut stream, mut catalog) =
            accept_status_consumer(&input.listener, &input.key, &input.daemon_id).await;
        if initially_missing {
            reply_to(
                &mut stream,
                &catalog,
                json!({
                    "op": "catalog.list", "generation": 1, "modules": [],
                    "subc_ops": ["catalog.list", "route.open"],
                }),
            )
            .await;
            catalog = read_raw_inventory_frame(&mut stream, "catalog after missing holder").await;
        }
        assert_eq!(frame_operation(&catalog).as_deref(), Some("catalog.list"));
        reply_to(&mut stream, &catalog, holder_catalog()).await;
        let route_open = read_raw_inventory_frame(&mut stream, "route.open").await;
        let body: Value =
            serde_json::from_slice(&route_open.body).expect("route.open request body");
        assert_eq!(body["op"], "route.open");
        assert_eq!(
            body["target"],
            json!({ "kind": "management_surface", "module_id": "prefrontal" })
        );
        assert_eq!(
            body["identity"],
            json!({ "harness": "opencode", "session": "session-1" })
        );
        reply_to(
            &mut stream,
            &route_open,
            json!({ "op": "route.open", "route_channel": 42, "route_epoch": 7 }),
        )
        .await;
        Self {
            stream,
            scope: format!("project:{}", input.root1.to_string_lossy()),
        }
    }

    async fn serve(&mut self, publishes: mpsc::Sender<PendingStatusPublish>) {
        use tokio::sync::oneshot;

        let mut revision = 0;
        let mut processed: Option<oneshot::Sender<()>> = None;
        loop {
            let frame = read_raw_inventory_frame(&mut self.stream, "holder request").await;
            // Catalog discovery and publishes run serially. The next request
            // proves the previous ack was processed; a sleep cannot prove it.
            if let Some(processed) = processed.take() {
                processed.send(()).expect("signal processed publish ack");
            }
            if frame_operation(&frame).as_deref() == Some("catalog.list") {
                reply_to(&mut self.stream, &frame, holder_catalog()).await;
                continue;
            }
            let body: Value =
                serde_json::from_slice(&frame.body).expect("status.publish request body");
            assert_eq!(body["method"], "status.publish");
            assert_eq!(body["params"]["scope"], self.scope);
            let (read_age, ack) = oneshot::channel();
            let (done, done_rx) = oneshot::channel();
            assert!(
                publishes
                    .send(PendingStatusPublish {
                        received_at: tokio::time::Instant::now(),
                        read_age,
                        processed: done_rx,
                    })
                    .await
                    .is_ok(),
                "status driver stopped"
            );

            let read_ago_ms = ack.await.expect("driver supplies reader age");
            let now_ms = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("clock after epoch")
                .as_millis() as u64;
            revision += 1;
            reply_to(
                &mut self.stream,
                &frame,
                json!({ "result": {
                    "epoch": 7,
                    "accepted_revision": revision,
                    "last_read_at_ms": read_ago_ms.map(|ago| now_ms - ago),
                } }),
            )
            .await;
            processed = Some(done);
        }
    }
}
