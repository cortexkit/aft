use aft_subc::testing::health_status::{decode_legacy_route_request, RouteRequest};
use serde_json::{json, Value};

#[test]
fn legacy_decoding_preserves_base_commit_identity() {
    // Legacy decoding uses op/params only after the untagged request fails.
    // A legacy schema_pin is an opaque token, not a parsed v1 schema pin.
    let health = crate::commands::health_digest::HEALTH_DIGEST_OPERATION;
    let cases = [
        (
            json!({"name":"status","arguments":{"extra":"雪"},"preview":true,"worker_session":true,"edit_slot_survives":true}),
            "status",
            json!({"extra":"雪"}),
            true,
        ),
        (
            json!({"op":health,"params":{"limit":3}}),
            health,
            json!({"limit":3}),
            false,
        ),
        (
            json!({"name":"status","arguments":{},"call_key":"legacy-key","schema_pin":"opaque-pin"}),
            "status",
            json!({}),
            false,
        ),
    ];
    for (body, name, arguments, flags) in cases {
        let decoded = decode_legacy_route_request(body.clone()).unwrap();
        let RouteRequest::ToolCall(call) = decoded else {
            panic!("expected tool call")
        };
        assert_eq!(call.name, name);
        assert_eq!(call.arguments, arguments);
        assert_eq!(call.preview, flags);
        assert_eq!(call.worker_session, flags);
        assert_eq!(call.edit_slot_survives, flags.then_some(true));
        assert_eq!(
            call.call_key.as_deref(),
            body.get("call_key").and_then(Value::as_str)
        );
        assert_eq!(
            call.schema_pin.as_deref(),
            body.get("schema_pin").and_then(Value::as_str)
        );
        if let Ok(base) =
            serde_json::from_slice::<RouteRequest>(&serde_json::to_vec(&body).unwrap())
        {
            assert_eq!(
                format!("{base:?}"),
                format!("{:?}", RouteRequest::ToolCall(call))
            );
        } else {
            assert_eq!(name, health);
        }
    }
    assert!(matches!(
        decode_legacy_route_request(json!({"op":"bg_events", "name":"status"})).unwrap(),
        RouteRequest::BgEvents(_)
    ));
}
