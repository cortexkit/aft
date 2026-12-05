use super::*;

fn permission_required() -> Response {
    Response::error_with_data(
        "run-shell",
        crate::protocol::ERROR_PERMISSION_REQUIRED,
        "bash command requires permission",
        json!({"asks": [{"kind": "escalation", "command": "make"}]}),
    )
}

#[test]
fn run_shell_permission_ask_is_refused_permission_ask_unavailable() {
    let refused = refuse_run_permission_ask(permission_required(), true);
    assert!(!refused.success);
    assert_eq!(refused.data["code"], "permission_ask_unavailable");
    assert_eq!(refused.data["permission"], "bash");
    assert_eq!(
        refused.data["resource"],
        json!([{"kind": "escalation", "command": "make"}])
    );
    // The head's direct call keeps its ordinary approval request.
    let direct = refuse_run_permission_ask(permission_required(), false);
    assert_eq!(
        direct.data["code"],
        crate::protocol::ERROR_PERMISSION_REQUIRED
    );
}
