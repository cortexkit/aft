use super::*;

#[test]
fn runon_refusal_logs_checked_scope_route_and_unavailable_or_refused_reason() {
    let scope = crate::db::access_grants::ScopeKey {
        owner: "worker-owner".into(),
        scope_ref: "worker-scope".into(),
        epoch: 7,
    };
    let _scope = crate::access_policy::scope_guard(Some(scope));
    let _ask =
        crate::access_policy::ask_route_guard(Some(crate::access_policy::AskRoute::Unavailable));
    for (code, classification) in [
        ("remote_run_refused", "refused"),
        ("grants_unavailable", "unavailable"),
        ("read_deadline_exceeded", "unavailable"),
    ] {
        let response = Response::error("runon-call", code, "reason\ncontinued");
        let (_, lines) = crate::logging::capture_log_lines(|| {
            log_runon_refusal(route_key(4855, 2), "worker-session", &response);
        });
        assert_eq!(lines.len(), 1, "{lines:?}");
        let line = &lines[0];
        for field in [
            "runon refused:",
            "session=\"worker-session\"",
            "route=4855@2",
            "request=\"runon-call\"",
            "scope_ref: \"worker-scope\"",
            "epoch: 7",
            "grant_denial=None",
            "ask_route=unavailable",
            &format!("classification={classification}"),
            &format!("code={code}"),
            "reason=\"reason\\ncontinued\"",
        ] {
            assert!(line.contains(field), "missing {field}: {line}");
        }
    }
    let (_, lines) = crate::logging::capture_log_lines(|| {
        log_runon_refusal(
            route_key(4855, 2),
            "worker-session",
            &Response::success("accepted", json!({})),
        );
    });
    assert!(lines.is_empty(), "{lines:?}");
}
