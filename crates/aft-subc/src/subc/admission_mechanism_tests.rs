//! Route request decoding and admission bookkeeping tests.

use super::*;

#[test]
fn decoded_request_metadata_is_reused_after_deferral() {
    let mut decoded = DecodedFrame {
        parsed_body: Default::default(),
        confinement: None,
        launch_restore: None,
        codemode_policies: None,
        frame: Frame::build(
            FrameType::Request,
            control_flags(),
            42,
            1,
            7,
            br#"{"name":"read","arguments":{"filePath":"README.md"}}"#.to_vec(),
        )
        .unwrap(),
        phase_trace: PhaseTrace::new(Instant::now()),
    };
    assert_eq!(decoded.body().unwrap()["name"], "read");
    decoded.frame.body.clear();
    assert_eq!(decoded.body().unwrap()["name"], "read");
    assert_eq!(
        decoded.parsed_body.into_inner().unwrap().unwrap()["arguments"]["filePath"],
        "README.md"
    );
}

#[test]
fn deferred_poll_interval_cache_tracks_registration_and_removal() {
    let (_dir, root) = test_support::test_root("poll-interval-cache");
    let mut registry = PendingSubcResponses::default();
    registry.register(PendingSubcResponse {
        custody_identity: None,
        io_budget: None,
        ledger_key: None,
        route: route_key(42, 1),
        corr: 3,
        flags: control_flags(),
        ver: PROTOCOL_VERSION,
        root,
        session_id: "session".into(),
        bare_name: "inspect".into(),
        watch: None,
        format_context: crate::subc_format::FormatContext::default(),
        bind_trust: BindTrust::FirstParty,
        pending: PendingResponse::polling(
            "poll-cache".into(),
            "session".into(),
            "inspect".into(),
            Box::new(|_| None),
        ),
        surface_downgraded: false,
        phase_trace: PhaseTrace::new(Instant::now()),
        held_since: Instant::now(),
    });
    assert_eq!(
        registry.minimum_poll_interval,
        Some(Duration::from_millis(100))
    );
    registry.cancel_request(route_key(42, 1), 3);
    assert_eq!(registry.minimum_poll_interval, None);
    assert_eq!(registry.timer_poll_interval(), None);
}

#[test]
fn core_tool_membership_has_one_routing_source() {
    let formatter = std::fs::read_to_string(
        Path::new(crate::test_support::manifest_dir()).join("../aft-tools/src/subc_format.rs"),
    )
    .expect("read tool formatter source");
    for (source, signature) in [
        (
            include_str!("manifest.rs"),
            "pub(super) fn is_subc_agent_core_tool",
        ),
        (formatter.as_str(), "fn is_core_agent_tool"),
    ] {
        let body = source
            .split(signature)
            .nth(1)
            .unwrap()
            .split('}')
            .next()
            .unwrap();
        assert!(body.contains("crate::subc_translate::supports_tool"));
        assert!(!body.contains("matches!"));
    }
}

#[test]
fn standing_selects_one_actor_before_cloning_its_configuration() {
    let source = include_str!("standing.rs");
    let body = source
        .split("fn observe_config_snapshot(&self)")
        .nth(1)
        .unwrap()
        .split("pub(super) fn begin_session_bind")
        .next()
        .unwrap();
    assert!(body.find(".min_by(").unwrap() < body.find(".as_ref().clone()").unwrap());
    assert!(!body.contains(".collect::<Vec<_>>()"));
}

/// `call_key` and `schema_pin` decode from the request body and are held
/// to subc-protocol's shape; a refusal names the field that failed.
#[test]
fn tool_call_decodes_and_validates_call_key_and_schema_pin() {
    let call: ToolCallRequest = serde_json::from_value(json!({
        "name": "read",
        "arguments": {},
        "call_key": "run-7:call-3",
        "schema_pin": "catalog:v3",
    }))
    .expect("decode tool call");
    assert_eq!(call.call_key.as_deref(), Some("run-7:call-3"));
    assert_eq!(call.schema_pin.as_deref(), Some("catalog:v3"));
    assert!(validate_opaque_call_fields(&call).is_ok());

    let request_frame = Frame::build(
        FrameType::Request,
        subc_protocol::Flags::new(false, subc_protocol::Priority::Interactive, false),
        1,
        1,
        7,
        Vec::new(),
    )
    .expect("request frame");
    for (body, field) in [
        (
            json!({ "name": "read", "call_key": "has space" }),
            "call_key",
        ),
        (json!({ "name": "read", "schema_pin": "" }), "schema_pin"),
        (
            json!({ "name": "read", "call_key": "ok", "schema_pin": "pin\u{7f}" }),
            "schema_pin",
        ),
        (
            json!({ "name": "read", "schema_pin": "p".repeat(257) }),
            "schema_pin",
        ),
    ] {
        let call: ToolCallRequest = serde_json::from_value(body.clone()).expect("decode");
        let error = validate_opaque_call_fields(&call).expect_err("malformed token");
        assert_eq!(error.field(), field, "{body}");
        let refusal = opaque_field_refusal_frame(&request_frame, &error).expect("frame");
        assert_eq!(refusal.header.ty, FrameType::Error);
        assert_eq!(refusal.header.corr, 7);
        let error_body: ErrorBody = serde_json::from_slice(&refusal.body).expect("body");
        assert_eq!(error_body.code, "invalid_request");
        assert_eq!(error_body.detail, Some(json!({ "field": field })), "{body}");
    }
}
