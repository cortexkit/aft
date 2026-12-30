use aft::context::StatusBarCountValues;

#[test]
fn truthful_count_shape_keeps_proven_values_and_omits_unproven_categories() {
    let values = StatusBarCountValues {
        errors: None,
        warnings: None,
        todos: Some(7),
        disabled_categories: Default::default(),
        ..Default::default()
    };

    assert_eq!(values.todos, Some(7));
    assert_eq!(values.errors, None);
    assert_eq!(values.warnings, None);
}

#[test]
fn truthful_counts_and_inspect_payload_stay_out_of_agent_response_transport_seams() {
    let context = include_str!("../../aft-engine/src/context.rs");
    let inspect = include_str!("../../aft-tools/src/commands/inspect.rs");
    let response_finalize = include_str!("../../aft-tools/src/response_finalize.rs");
    let subc_format = include_str!("../../aft-tools/src/subc_format.rs");
    let dispatch = include_str!("../src/dispatch.rs");
    let pipe = include_str!("../src/pipe/mod.rs");

    assert!(context.contains("pub struct StatusBarCountValues"));
    assert!(context.contains("pub errors: Option<usize>"));
    assert!(context.contains("pub todos: Option<usize>"));
    assert!(!context.contains("todos: tier2.todos.unwrap_or(0)"));

    // The agent-visible AFT bar renders the truthful values (a category with no
    // value shows `?`, never 0). The runner's KV update shares the finalizer's
    // count sample, so a busy snapshot cannot clear the last segment.
    assert_eq!(
        response_finalize
            .matches("ctx.try_status_bar_count_values()")
            .count(),
        1,
        "the bar and runner status must share one sample of the truthful counts"
    );
    assert!(
        !subc_format.contains("status_bar_count_values"),
        "subc formatting may not bypass response finalization with truthful counts"
    );
    assert!(
        !dispatch.contains("status_bar_count_values") && !pipe.contains("status_bar_count_values"),
        "the main transport dispatch may not inject truthful counts directly"
    );
    assert!(inspect.contains("let payload = build_inspect_payload("));

    let payload_builder = inspect
        .find("fn build_inspect_payload")
        .expect("inspect payload builder exists");
    let payload_end = inspect[payload_builder..]
        .find("fn render_inspect_text")
        .map(|offset| payload_builder + offset)
        .expect("inspect text renderer follows the payload builder");
    let inspect_payload = &inspect[payload_builder..payload_end];
    assert!(
        !inspect_payload.contains("status_bar_count_values"),
        "aft_inspect responses are produced by build_inspect_payload, not count values"
    );
}

#[test]
fn inspect_outcomes_refresh_status_counts_before_the_freshness_gate() {
    let inspect = include_str!("../../aft-tools/src/commands/inspect.rs");

    assert!(inspect.contains("refresh_status_bar_counts(ctx, &outcomes);"));
    assert!(inspect.contains("ctx.update_status_bar_todos("));
    // Whatever the collection proved must feed the bar even if `fresh_payloads`
    // refuses the inspect payload.
    let refresh_at = inspect
        .find("refresh_status_bar_counts(ctx, &outcomes);")
        .expect("counts refresh call site");
    let gate_at = inspect
        .find("let payloads = match fresh_payloads(&outcomes")
        .expect("freshness gate call site");
    assert!(
        refresh_at < gate_at,
        "counts must refresh before the freshness gate can refuse the payload"
    );
}
