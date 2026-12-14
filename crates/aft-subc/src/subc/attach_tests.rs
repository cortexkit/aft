//! Attach retry, authentication, and connection-exit tests.

use super::*;

#[test]
fn subc_startup_takes_storage_lease_before_connecting() {
    use aft_base::cache_location::with_legacy_daemon_processes_for_test;
    use aft_engine::test_bridge::search_misc::root_cache::acquire_cache_cleanup_lease;

    let temp = tempfile::tempdir().unwrap();
    let storage = temp.path().join("storage");
    crate::private_storage::create_dir_all(&storage).unwrap();
    let ctx = Arc::new(AppContext::from_app(
        crate::test_app(),
        Config {
            storage_dir: Some(storage.clone()),
            ..Default::default()
        },
    ));
    // Only the exclusive cleanup lease scans for older daemons. Startup takes the shared lease.
    let acquire_cleanup_lease = || {
        with_legacy_daemon_processes_for_test(String::new(), || {
            acquire_cache_cleanup_lease(&storage).unwrap()
        })
    };
    let cleanup = acquire_cleanup_lease();
    let result = run_subc_mode(
        &temp.path().join("missing-connection.json"),
        Arc::clone(&ctx),
        Arc::new(Executor::new()),
        |_, _| unreachable!("no routes have bound"),
        None,
    );
    assert!(
        matches!(result, Err(SubcError::StorageLease(_))),
        "{result:?}"
    );
    drop(cleanup);
    let result = run_subc_mode(
        &temp.path().join("missing-connection.json"),
        ctx,
        Arc::new(Executor::new()),
        |_, _| unreachable!("no routes have bound"),
        None,
    );
    assert!(
        matches!(result, Err(SubcError::ConnectionFile { .. })),
        "{result:?}"
    );
    // Failed attachment must release the daemon lease too.
    drop(acquire_cleanup_lease());
}

/// Only a daemon-requested stop may exit 0. The supervisor never respawns
/// a clean exit, so a fatal-actor teardown that mapped to Ok(()) left the
/// module down host-wide until a manual start (2026-09-11).
#[test]
fn only_a_graceful_goodbye_maps_to_a_clean_exit() {
    assert!(module_loop_exit_result(ModuleLoopExit::Graceful).is_ok());
    assert!(matches!(
        module_loop_exit_result(ModuleLoopExit::ConnectionLost),
        Err(SubcError::ConnectionLost)
    ));
    assert!(matches!(
        module_loop_exit_result(ModuleLoopExit::SkipSearchFlush),
        Err(SubcError::ActorFatal)
    ));
}

fn broken_pipe() -> SubcError {
    SubcError::FrameIo(subc_transport::FrameIoError::Io(io::Error::from(
        io::ErrorKind::BrokenPipe,
    )))
}

#[test]
fn connection_closed_after_a_drain_notice_is_a_clean_exit() {
    // The daemon announced the drain, then closed the connection: however
    // the close surfaced, the daemon ended this module on purpose.
    for (loop_result, writer_result) in [
        (Ok(ModuleLoopExit::ConnectionLost), Ok(())),
        (Err(SubcError::WriterClosed), Ok(())),
        (Err(broken_pipe()), Ok(())),
        (Ok(ModuleLoopExit::ConnectionLost), Err(broken_pipe())),
        (Ok(ModuleLoopExit::Graceful), Err(broken_pipe())),
    ] {
        assert_eq!(
            classify_connection_end(loop_result, writer_result, true).ok(),
            Some(ModuleLoopExit::Graceful)
        );
    }
}

#[test]
fn connection_closed_without_a_drain_notice_stays_a_lost_connection() {
    for loop_result in [
        Ok(ModuleLoopExit::ConnectionLost),
        Err(SubcError::WriterClosed),
        Err(broken_pipe()),
    ] {
        assert_eq!(
            classify_connection_end(loop_result, Ok(()), false).ok(),
            Some(ModuleLoopExit::ConnectionLost)
        );
    }
    assert_eq!(
        classify_connection_end(Ok(ModuleLoopExit::Graceful), Err(broken_pipe()), false).ok(),
        Some(ModuleLoopExit::Graceful)
    );
}

#[test]
fn real_failures_keep_their_error_even_after_a_drain_notice() {
    assert!(matches!(
        classify_connection_end(Err(SubcError::WriterBackpressureTimeout), Ok(()), true),
        Err(SubcError::WriterBackpressureTimeout)
    ));
    assert_eq!(
        classify_connection_end(Ok(ModuleLoopExit::SkipSearchFlush), Ok(()), true).ok(),
        Some(ModuleLoopExit::SkipSearchFlush)
    );
}

#[test]
fn fatal_panic_responses_are_detected_and_noted() {
    let panic = Response::error(
        "req-fatal",
        "actor_fatal",
        "start byte index 7 is not a char boundary",
    );
    assert!(note_fatal_panic_response(&panic));
    let ordinary = Response::error("req-ok", "invalid_request", "missing field");
    assert!(!note_fatal_panic_response(&ordinary));
}

fn attach_error(kind: io::ErrorKind) -> SubcError {
    SubcError::Connect {
        endpoint: "127.0.0.1:1".to_string(),
        source: io::Error::new(kind, "constructed attach failure"),
    }
}

fn auth_io_error(kind: io::ErrorKind) -> SubcError {
    SubcError::Auth {
        endpoint: "127.0.0.1:1".to_string(),
        source: subc_transport::AuthError::Io {
            stage: subc_transport::AuthStage::ServerProof,
            source: io::Error::new(kind, "constructed auth failure"),
        },
    }
}

#[test]
fn initial_attach_error_classifier_distinguishes_transient_and_permanent_failures() {
    let transient_errors = vec![
        attach_error(io::ErrorKind::ConnectionRefused),
        attach_error(io::ErrorKind::TimedOut),
        attach_error(io::ErrorKind::ConnectionReset),
        auth_io_error(io::ErrorKind::ConnectionAborted),
        auth_io_error(io::ErrorKind::BrokenPipe),
        SubcError::Auth {
            endpoint: "127.0.0.1:1".to_string(),
            source: subc_transport::AuthError::UnexpectedEof {
                stage: subc_transport::AuthStage::ServerProof,
                expected: 4,
                actual: 0,
            },
        },
        SubcError::Auth {
            endpoint: "127.0.0.1:1".to_string(),
            source: subc_transport::AuthError::Timeout {
                stage: subc_transport::AuthStage::ServerProof,
                deadline: AUTH_DEADLINE,
            },
        },
    ];
    for error in &transient_errors {
        assert_eq!(
            classify_attach_error(error),
            AttachErrorClass::Transient,
            "expected transient: {error}"
        );
    }

    let permanent_errors = vec![
        attach_error(io::ErrorKind::PermissionDenied),
        auth_io_error(io::ErrorKind::InvalidData),
        SubcError::Auth {
            endpoint: "127.0.0.1:1".to_string(),
            source: subc_transport::AuthError::InvalidServerProof,
        },
        SubcError::Auth {
            endpoint: "127.0.0.1:1".to_string(),
            source: subc_transport::AuthError::DaemonIdMismatch,
        },
        SubcError::ConnectionFile {
            path: PathBuf::from("subc-connection.json"),
            source: subc_transport::ConnectionFileError::Invalid {
                reason: "constructed invalid file".to_string(),
            },
        },
        SubcError::NoEndpoint {
            path: PathBuf::from("subc-connection.json"),
        },
        SubcError::InvalidEndpoint {
            path: PathBuf::from("subc-connection.json"),
            endpoint: "not-an-ip:1234".to_string(),
        },
    ];
    for error in &permanent_errors {
        assert_eq!(
            classify_attach_error(error),
            AttachErrorClass::Permanent,
            "expected permanent: {error}"
        );
    }
}

#[test]
fn incompatible_wire_version_is_rejected_before_tcp_connect() {
    let conn_dir = tempfile::tempdir().expect("connection tempdir");
    let conn_path = conn_dir.path().join("subc-connection.json");
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind listener");
    listener
        .set_nonblocking(true)
        .expect("set listener nonblocking");
    let port = listener.local_addr().expect("listener addr").port();
    connection_file::write_atomic(
        &conn_path,
        &connection_file::ConnectionInfo {
            schema: connection_file::SCHEMA_VERSION,
            wire_version: Some(PROTOCOL_VERSION.wrapping_add(1)),
            endpoints: vec![connection_file::Endpoint {
                host: "127.0.0.1".to_string(),
                port,
            }],
            key: vec![0x42; subc_transport::KEY_LEN],
            daemon_id: [0x24; subc_transport::DAEMON_ID_LEN],
            pid: std::process::id(),
            daemon_ver: "subc-test".to_string(),
        },
    )
    .expect("write connection file");

    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("test runtime");
    let result = runtime.block_on(connect_and_authenticate_with_policy(
        &conn_path,
        AttachRetryPolicy {
            budget: Duration::from_secs(1),
            initial_backoff: Duration::from_millis(5),
            max_backoff: Duration::from_millis(10),
            jitter_percent: 0,
        },
        None,
    ));
    assert!(matches!(
        result,
        Err(SubcError::ConnectionFile {
            source: connection_file::ConnectionFileError::WireVersionMismatch { .. },
            ..
        })
    ));
    assert!(matches!(
        listener.accept(),
        Err(error) if error.kind() == std::io::ErrorKind::WouldBlock
    ));
}

#[test]
fn initial_attach_unreachable_endpoint_retries_until_budget_then_fails_loud() {
    let conn_dir = tempfile::tempdir().expect("connection tempdir");
    let conn_path = conn_dir.path().join("subc-connection.json");
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("reserve port");
    let port = listener.local_addr().expect("reserved addr").port();
    drop(listener);
    connection_file::write_atomic(
        &conn_path,
        &connection_file::ConnectionInfo {
            schema: connection_file::SCHEMA_VERSION,
            wire_version: Some(PROTOCOL_VERSION),
            endpoints: vec![connection_file::Endpoint {
                host: "127.0.0.1".to_string(),
                port,
            }],
            key: vec![0x42; subc_transport::KEY_LEN],
            daemon_id: [0x24; subc_transport::DAEMON_ID_LEN],
            pid: std::process::id(),
            daemon_ver: "subc-test".to_string(),
        },
    )
    .expect("write connection file");

    let policy = AttachRetryPolicy {
        budget: Duration::from_millis(40),
        initial_backoff: Duration::from_millis(5),
        max_backoff: Duration::from_millis(10),
        jitter_percent: 0,
    };
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("test runtime");
    let started_at = Instant::now();
    let result = runtime.block_on(connect_and_authenticate_with_policy(
        &conn_path, policy, None,
    ));
    let elapsed = started_at.elapsed();
    let error = match result {
        Ok(_) => panic!("unreachable endpoint unexpectedly attached"),
        Err(error) => error,
    };

    assert!(matches!(error, SubcError::Connect { .. }), "{error}");
    assert!(
        elapsed >= Duration::from_millis(35),
        "retry budget ended too early: {elapsed:?}"
    );
    assert!(
        elapsed < Duration::from_secs(1),
        "retry budget was not bounded: {elapsed:?}"
    );
}
