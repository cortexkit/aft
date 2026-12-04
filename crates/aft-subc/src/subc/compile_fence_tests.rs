//! Source guards for frame-loop ordering, logging, and test-only hooks.

fn compact(source: &str) -> String {
    source.chars().filter(|ch| !ch.is_whitespace()).collect()
}

#[test]
fn frame_loop_contains_no_direct_stderr_io() {
    let source = include_str!("frame_loop.rs");
    let body = source
        .split_once("async fn run_module_loop_with_task_scopes<")
        .unwrap()
        .1
        .split_once("fn classify_connection_end(")
        .unwrap()
        .0;
    assert!(body.contains("tokio::select!"));
    assert!(body.contains("mark_frame_loop_tick"));
    for primitive in [
        "eprintln!",
        "eprint!",
        "io::stderr",
        "libc::write",
        "write_stderr_once",
        "write_stderr_diagnostic",
        "write_terminal_log_sync",
        "flush_durable_log",
    ] {
        assert!(
            !body.contains(primitive),
            "frame loop bypasses its nonblocking log path: {primitive}"
        );
    }
}

#[test]
fn cancelled_admission_errors_cannot_bypass_connection_teardown() {
    let source = include_str!("frame_loop.rs");
    let branch = source
        .split("if ledger_waited && ledger_edge.finish_waiting(&frame)")
        .nth(1)
        .unwrap()
        .split("let result = if management_routes")
        .next()
        .unwrap();
    assert!(
        !branch.contains('?'),
        "cancelled admissions must leave through loop_result, not return early"
    );
    assert_eq!(branch.matches("break Err(error)").count(), 1);
    assert!(branch.contains("wire::spawn_reliable_writer_frame"));
    assert!(
        !branch.contains(".await"),
        "delivery of a cancelled admission must not park the receive loop"
    );
}

#[test]
fn forced_promotion_failure_requires_explicit_test_hooks() {
    let source = compact(include_str!("bash.rs"));
    assert!(source.contains("#[cfg(any(test,feature=\"test-timing-hooks\"))]letforced=std::env::var_os(\"AFT_TEST_FORCE_SUBC_BASH_PROMOTE_ERROR\")"));
}

#[test]
fn subc_delay_and_ttl_hooks_require_explicit_test_hooks() {
    let source = compact(include_str!("bash_elicitation.rs"));
    assert!(source.contains("#[cfg(any(test,feature=\"test-timing-hooks\"))]{ifletOk(raw)=std::env::var(\"AFT_TEST_SUBC_BASH_ELICITATION_TTL_MS\")"));
    let source = compact(include_str!("../../../aft-base/src/subc_config.rs"));
    assert!(source.contains("#[cfg(any(any(test,feature=\"test-support\"),feature=\"test-timing-hooks\"))]ifletSome(delay_ms)=std::env::var(\"AFT_TEST_SUBC_CONFIG_READ_DELAY_MS\")"));
}
