//! Configure refusal to RouteBind error-code mapping tests.

use super::*;

#[test]
fn retention_binding_lock_timeout_is_a_retryable_bind_refusal() {
    let response = Response::error(
        "bind",
        "retention_binding_unavailable",
        "cannot protect checkout cache binding: timed out acquiring filesystem lock",
    );
    assert_eq!(
        route_bind_error_code_for_configure_response(&response),
        "actor_not_ready"
    );
}

#[test]
fn unknown_configure_refusals_stay_config_divergence() {
    let response = Response::error("bind", "some_new_refusal", "x");
    assert_eq!(
        route_bind_error_code_for_configure_response(&response),
        "config_divergence"
    );
}
