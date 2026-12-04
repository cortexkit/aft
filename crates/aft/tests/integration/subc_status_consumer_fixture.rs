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

    let mut holder =
        FakeStatusHolder::accept(&input.listener, &input.key, &input.daemon_id, &input.root1).await;
    holder.ack_next_publish(None).await;

    // The route to the holder is live, but nothing reads the scope.
    assert_eventual_bar(
        &mut stream,
        81_000,
        22,
        "live holder route without a reader",
    )
    .await;
    send_connection_goodbye(&mut stream).await;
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
