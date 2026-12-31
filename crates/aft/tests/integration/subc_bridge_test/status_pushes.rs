//! Waiting for the status messages that AFT sends by itself.

use super::*;

/// Waits for the status that `subc_test_emit_status` sent as call `corr`.
///
/// AFT keeps only the newest status of a project. A real one can therefore take
/// the place of the test's before it goes out, so the test sends its own again,
/// under a name of its own. Statuses arrive in the order they were sent: once the
/// newest attempt is there, no earlier one can follow it.
pub(super) async fn expect_status_pushes_for_tool(
    stream: &mut tokio::net::TcpStream,
    corr: u64,
    marker: &str,
    seq: u64,
    expected_channels: HashSet<u16>,
) -> Vec<Value> {
    let deadline = Instant::now() + Duration::from_secs(30);
    let mut attempt = 0;
    let mut newest = marker.to_owned();
    let mut waiting_for = Some(corr);
    let mut other_status = false;
    let mut pushes = Vec::new();
    let mut channels = HashSet::new();

    while waiting_for.is_some() || channels != expected_channels {
        if waiting_for.is_none() && other_status {
            other_status = false;
            attempt += 1;
            newest = format!("{marker}, attempt {attempt}");
            pushes.clear();
            channels.clear();
            let again = corr + 100_000 * attempt;
            let status = json!({ "marker": newest, "seq": seq });
            send_tool_call(stream, 1, again, "subc_test_emit_status", status).await;
            waiting_for = Some(again);
        }
        let now = Instant::now();
        assert!(now < deadline, "timed out waiting for push marker {newest}");
        let remaining = deadline.saturating_duration_since(now);
        let frame = tokio::time::timeout(remaining, read_subc_frame(stream))
            .await
            .unwrap_or_else(|_| panic!("timed out waiting for push marker {newest}"))
            .expect("read frame")
            .unwrap_or_else(|| panic!("EOF waiting for push marker {newest}"));
        match frame.header.ty {
            FrameType::Push => {
                assert_eq!(frame.header.corr, 0, "Push frames are server-initiated");
                let body: Value = serde_json::from_slice(&frame.body).expect("push body");
                if push_marker(&body) == Some(newest.as_str()) {
                    channels.insert(frame.header.channel);
                    pushes.push(body);
                } else if push_marker(&body).is_none() && body["type"] == "status_changed" {
                    other_status = true;
                }
            }
            FrameType::Response if Some(frame.header.corr) == waiting_for => {
                let response = tool_response_json(&frame);
                assert!(
                    response["success"].as_bool().unwrap_or(false),
                    "emit tool response should succeed: {response:?}"
                );
                waiting_for = None;
            }
            other => panic!("unexpected frame while waiting for push marker {newest}: {other:?}"),
        }
    }

    assert_eq!(channels, expected_channels);
    pushes
}

pub(super) async fn expect_status_pushes_for_marker_seq(
    stream: &mut tokio::net::TcpStream,
    marker: &str,
    seq: u64,
    required_channels: HashSet<u16>,
    allowed_channels: HashSet<u16>,
) -> Vec<Value> {
    // required vs allowed: see expect_route_bind_ack_status_and_bash_completed_pushes.
    let deadline = Instant::now() + Duration::from_secs(90);
    let mut pushes = Vec::new();
    let mut channels = HashSet::new();

    while !channels.is_superset(&required_channels) {
        let now = Instant::now();
        assert!(
            now < deadline,
            "timed out waiting for push marker {marker} seq {seq}"
        );
        let remaining = deadline.saturating_duration_since(now);
        let frame = tokio::time::timeout(remaining, read_subc_frame(stream))
            .await
            .unwrap_or_else(|_| panic!("timed out waiting for push marker {marker} seq {seq}"))
            .expect("read frame")
            .unwrap_or_else(|| panic!("EOF waiting for push marker {marker} seq {seq}"));
        match frame.header.ty {
            FrameType::Push => {
                assert_eq!(frame.header.corr, 0, "Push frames are server-initiated");
                let body: Value = serde_json::from_slice(&frame.body).expect("push body");
                if push_marker(&body) == Some(marker) && push_seq(&body) == Some(seq) {
                    assert!(
                        allowed_channels.contains(&frame.header.channel),
                        "status push {marker} seq {seq} leaked to unexpected channel {}",
                        frame.header.channel
                    );
                    if required_channels.contains(&frame.header.channel) {
                        channels.insert(frame.header.channel);
                        pushes.push(body);
                    }
                }
            }
            other => panic!(
                "unexpected frame while waiting for push marker {marker} seq {seq}: {other:?}"
            ),
        }
    }

    assert_eq!(channels, required_channels);
    pushes
}
