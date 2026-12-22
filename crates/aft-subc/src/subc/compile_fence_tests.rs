//! Source guards for frame-loop ordering, logging, and test-only hooks.

fn compact(source: &str) -> String {
    source.chars().filter(|ch| !ch.is_whitespace()).collect()
}

#[test]
fn frame_loop_contains_no_direct_stderr_io() {
    let source = include_str!("frame_loop.rs");
    let body = source
        .split_once("async fn run_module_loop_with_task_scopes(")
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
    // The frame loop ends every recorded call through `take_admitted`, which
    // delivers the cancellation. Both halves of that branch are checked here.
    let calls: Vec<_> = include_str!("frame_loop.rs")
        .split("ledger_edge.take_admitted(")
        .skip(1)
        .collect();
    assert_eq!(calls.len(), 3, "check a new caller's error handling too");
    for call in calls {
        let (handling, _) = call
            .split_once("Err(error) => break Err(error),")
            .expect("an error leaves through loop_result");
        assert!(
            !handling.contains('?') && !handling.contains("break"),
            "cancelled admissions must leave through loop_result, not return early"
        );
        assert!(handling.contains("Ok(false) => continue,"));
        assert_eq!(
            handling.matches(".await").count(),
            1,
            "only take_admitted itself is awaited: {handling}"
        );
    }
    let branch = include_str!("tool_provider/admission_close.rs")
        .split_once("async fn take_admitted(")
        .unwrap()
        .1
        .split_once("if self.finish_waiting(request) {")
        .unwrap()
        .1
        .split_once("Ok(true)")
        .unwrap()
        .0;
    assert!(!branch.contains('?'));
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
