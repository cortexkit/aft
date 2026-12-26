use super::*;

fn read(repository: &str) -> Operation {
    Operation::ReadRequest {
        request: serde_json::from_value(json!({
            "action":"github.repo.get", "repository":repository, "args":{"path":""}
        }))
        .unwrap(),
    }
}

// A refusal carries the daemon's explanation (for an unknown query key it
// names the key and the allowed ones). The worker-facing error must keep it,
// or a refused command can't be corrected without reading broker traffic.
#[cfg(unix)]
#[test]
fn broker_refusal_error_keeps_the_daemon_message() {
    use std::io::{Read, Write};
    let root = tempfile::tempdir().unwrap();
    let socket = root.path().join("broker.sock");
    let capability_file = root.path().join("capability");
    std::fs::write(&capability_file, "0123456789abcdef0123456789abcdef").unwrap();
    let listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
    let server = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let mut size = [0u8; 4];
        stream.read_exact(&mut size).unwrap();
        let mut request = vec![0u8; u32::from_be_bytes(size) as usize];
        stream.read_exact(&mut request).unwrap();
        let reply = serde_json::to_vec(&serde_json::json!({
            "status": "error",
            "data": {
                "refusal_code": "worker_query_key_not_allowed",
                "message": "query key `sort` is not allowed; allowed keys: page, per_page"
            }
        }))
        .unwrap();
        stream
            .write_all(&(reply.len() as u32).to_be_bytes())
            .unwrap();
        stream.write_all(&reply).unwrap();
    });
    let client = Client {
        socket,
        capability_file,
    };
    let error = request(&client, Operation::SessionContext, Duration::from_secs(5)).unwrap_err();
    server.join().unwrap();
    assert_eq!(
        error,
        "worker read broker refused: worker_query_key_not_allowed: query key `sort` is not allowed; allowed keys: page, per_page"
    );
}

fn broker_reply_roundtrip(data: Value) -> Result<Value, String> {
    broker_reply_roundtrip_with_cap(data, crate::gh_shim::read_contract::MAX_READ_REPLY_BYTES)
}

fn broker_reply_roundtrip_with_cap(data: Value, body_cap: u64) -> Result<Value, String> {
    let root = tempfile::tempdir().unwrap();
    let socket = root.path().join("broker.sock");
    let capability_file = root.path().join("capability");
    std::fs::write(&capability_file, "0123456789abcdef0123456789abcdef").unwrap();
    let listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
    listener.set_nonblocking(true).unwrap();
    let server = std::thread::spawn(move || {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            let listener = tokio::net::UnixListener::from_std(listener).unwrap();
            let (mut stream, _) = listener.accept().await.unwrap();
            read_frame(&mut stream, MAX_FRAME).await.unwrap();
            write_reply(&mut stream, RelayReply { ok: true, data }, body_cap)
                .await
                .unwrap();
        });
    });
    let result = request(
        &Client {
            socket,
            capability_file,
        },
        read("cortexkit/aft"),
        CALL_DEADLINE,
    );
    server.join().unwrap();
    result
}

#[test]
fn gh_shim_broker_large_read_replies_fit_the_body_cap() {
    let cap = crate::gh_shim::read_contract::MAX_READ_REPLY_BYTES as usize;
    for body in [
        "+line with a quote: \"\\\"\n".repeat(100_000),
        "\0".repeat(cap),
    ] {
        let result = json!({"status":200,"body":body,"next_page":null});
        let data = json!({
            "isError":false,
            "result":result,
            "structuredContent":result,
            "content":[{"type":"text","text":serde_json::to_string_pretty(&result).unwrap()}]
        });
        #[derive(serde::Serialize)]
        struct LegacyEnvelope<'a> {
            status: &'static str,
            data: &'a Value,
        }
        let legacy_size = json_len(&LegacyEnvelope {
            status: "ok",
            data: &data,
        })
        .unwrap();
        assert!(body.len() <= cap);
        assert!(
            legacy_size as usize > MAX_RESPONSE,
            "fixture must exceed the old wire cap"
        );
        let reply = broker_reply_roundtrip(data).expect("valid bodies must survive broker framing");
        assert_eq!(reply["result"]["body"], body);
        assert!(reply.get("content").is_none());
        assert!(reply.get("structuredContent").is_none());
    }
}

#[test]
fn gh_shim_broker_refuses_bodies_over_each_cap_with_code_and_size() {
    let bulk_cap = crate::gh_shim::read_contract::MAX_READ_REPLY_BYTES;
    let error = broker_reply_roundtrip(json!({
        "isError":false,
        "result":{"status":200,"body":"x".repeat(bulk_cap as usize + 1),"next_page":null}
    }))
    .unwrap_err();
    assert!(error.contains("response_too_large"), "{error}");
    assert!(error.contains("3145729 bytes"), "{error}");
    assert!(error.contains("3145728 bytes"), "{error}");
    assert!(error.contains("(3 MiB)"), "{error}");
    assert!(!error.contains("reply unavailable"), "{error}");

    // A lean Plexus reply (no `isError`) is held to the same body cap.
    let error = broker_reply_roundtrip(json!({
        "result":{"status":200,"body":"x".repeat(bulk_cap as usize + 1),"next_page":null}
    }))
    .unwrap_err();
    assert!(error.contains("response_too_large"), "{error}");
    let lean = json!({"result":{"status":200,"body":"ok","next_page":null}});
    assert_eq!(broker_reply_roundtrip(lean.clone()).unwrap(), lean);

    // The refusal frame itself carries `refusal_code` and the exact numbers.
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async {
        for (data, expected_len) in [
            (
                json!({"isError":false,"result":{"status":200,"body":"x".repeat(bulk_cap as usize + 1),"next_page":null}}),
                bulk_cap as usize + 1,
            ),
            (
                json!({"result":{"status":200,"body":"x".repeat(bulk_cap as usize + 1),"next_page":null}}),
                bulk_cap as usize + 1,
            ),
        ] {
            let (mut writer, mut reader) = tokio::io::duplex(65_536);
            write_reply(&mut writer, RelayReply { ok: true, data }, bulk_cap)
                .await
                .unwrap();
            drop(writer);
            let frame = read_frame(&mut reader, MAX_RESPONSE).await.unwrap();
            let frame: Value = serde_json::from_slice(&frame).unwrap();
            assert_eq!(frame["status"], "error", "{frame}");
            assert_eq!(
                frame["data"]["refusal_code"],
                json!("response_too_large"),
                "{frame}"
            );
            assert_eq!(
                frame["data"]["message"],
                json!(format!(
                    "worker read response is {expected_len} bytes; cap is {bulk_cap} bytes (3 MiB); narrow the request"
                )),
                "{frame}"
            );
        }
    });

    // Job logs keep the 1 MiB window: one MiB passes, one byte over is refused.
    let log_cap = crate::gh_shim::read_contract::MAX_JOB_LOG_BYTES;
    assert_eq!(log_cap, 1_048_576);
    let full_log = "l".repeat(log_cap as usize);
    let log_result = json!({
        "body": full_log,
        "offset": 0,
        "length": log_cap,
        "total_bytes": log_cap,
    });
    let reply =
        broker_reply_roundtrip_with_cap(json!({"isError":false,"result":log_result}), log_cap)
            .expect("a 1 MiB job log window must pass the worker broker");
    assert_eq!(reply["result"]["body"], full_log);

    let over_log = "l".repeat(log_cap as usize + 1);
    for data in [
        json!({"isError":false,"result":{"body":over_log,"offset":0,"length":log_cap,"total_bytes":log_cap}}),
        json!({"result":{"body":over_log,"offset":0,"length":log_cap,"total_bytes":log_cap}}),
    ] {
        let error = broker_reply_roundtrip_with_cap(data, log_cap).unwrap_err();
        assert!(error.contains("response_too_large"), "{error}");
        assert!(error.contains("1048577 bytes"), "{error}");
        assert!(error.contains("1048576 bytes"), "{error}");
        assert!(error.contains("(1 MiB)"), "{error}");
    }
}

#[test]
fn gh_shim_broker_reply_shapes_keep_the_decoder_contract() {
    for data in [
        json!({"isError":false,"result":{"status":200,"body":{"files":["a","b"]},"next_page":null}}),
        json!({"isError":false,"result":{"items":[{"name":"a"}],"total_count":1,"incomplete_results":false,"next_page":null}}),
        json!({"isError":false,"result":{"body":"log\n","offset":0,"length":4,"total_bytes":4}}),
        json!({"isError":true,"error":{"code":"response_too_large","transmission":"not_sent","message":"upstream body exceeds 1048576 bytes"}}),
        json!({"isError":false,"result":{},"error":{"code":"ambiguous"}}),
    ] {
        assert_eq!(broker_reply_roundtrip(data.clone()).unwrap(), data);
    }
    let body_cap = crate::gh_shim::read_contract::MAX_READ_REPLY_BYTES;
    let wire_cap = max_encoded_reply_bytes(body_cap);
    let size = wire_cap + 1;
    let error = broker_reply_roundtrip(json!({"unexpected":"x".repeat(size)})).unwrap_err();
    assert!(error.contains("response_too_large"), "{error}");
    assert!(
        error.contains(&format!("wire cap is {wire_cap} bytes")),
        "{error}"
    );
    assert!(
        error.contains(&format!("read body cap is {body_cap} bytes")),
        "{error}"
    );
}

#[tokio::test]
async fn gh_shim_broker_chunk_lengths_are_bounded() {
    for (body_cap, header, chunk, expected) in [
        (
            crate::gh_shim::read_contract::MAX_READ_REPLY_BYTES,
            json!({"status":"chunked","bytes":max_encoded_reply_bytes(crate::gh_shim::read_contract::MAX_READ_REPLY_BYTES) + 1}),
            None,
            format!(
                "{} bytes; cap is {} bytes",
                max_encoded_reply_bytes(crate::gh_shim::read_contract::MAX_READ_REPLY_BYTES) + 1,
                max_encoded_reply_bytes(crate::gh_shim::read_contract::MAX_READ_REPLY_BYTES)
            ),
        ),
        // A job log's encoded ceiling stays near 1 MiB, not the bulk read ceiling.
        (
            crate::gh_shim::read_contract::MAX_JOB_LOG_BYTES,
            json!({"status":"chunked","bytes":max_encoded_reply_bytes(crate::gh_shim::read_contract::MAX_JOB_LOG_BYTES) + 1}),
            None,
            format!(
                "{} bytes; cap is {} bytes",
                max_encoded_reply_bytes(crate::gh_shim::read_contract::MAX_JOB_LOG_BYTES) + 1,
                max_encoded_reply_bytes(crate::gh_shim::read_contract::MAX_JOB_LOG_BYTES)
            ),
        ),
        (
            crate::gh_shim::read_contract::MAX_READ_REPLY_BYTES,
            json!({"status":"chunked","bytes":0}),
            None,
            "0 bytes; cap is".to_string(),
        ),
        (
            crate::gh_shim::read_contract::MAX_READ_REPLY_BYTES,
            json!({"status":"chunked","bytes":"unknown"}),
            None,
            "chunk length malformed".to_string(),
        ),
        (
            crate::gh_shim::read_contract::MAX_READ_REPLY_BYTES,
            json!({"status":"chunked","bytes":1}),
            Some(vec![b'x'; 2]),
            "frame is 2 bytes; cap is 1 bytes".to_string(),
        ),
        (
            crate::gh_shim::read_contract::MAX_READ_REPLY_BYTES,
            json!({"status":"chunked","bytes":MAX_FRAME + 1}),
            Some(vec![b'x'; MAX_FRAME + 1]),
            format!("frame is {} bytes; cap is {MAX_FRAME} bytes", MAX_FRAME + 1),
        ),
        (
            crate::gh_shim::read_contract::MAX_READ_REPLY_BYTES,
            json!({"status":"chunked","bytes":10}),
            Some(vec![b'x'; 1]),
            "reply chunk failed".to_string(),
        ),
    ] {
        let (mut writer, mut reader) = tokio::io::duplex(MAX_FRAME * 2);
        write_frame(&mut writer, &serde_json::to_vec(&header).unwrap())
            .await
            .unwrap();
        if let Some(chunk) = chunk {
            write_frame(&mut writer, &chunk).await.unwrap();
        }
        drop(writer);
        let error = read_reply(&mut reader, body_cap).await.unwrap_err();
        assert!(error.contains(&expected), "{error}");
    }
}

#[test]
fn gh_shim_broker_claimed_chunk_lengths_do_not_drive_allocation() {
    use aft_base::test_allocations::count_bytes_and_largest;

    fn framed_header(bytes: u64) -> Vec<u8> {
        let payload = serde_json::to_vec(&json!({"status":"chunked","bytes":bytes})).unwrap();
        let mut framed = (payload.len() as u32).to_be_bytes().to_vec();
        framed.extend_from_slice(&payload);
        framed
    }

    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let body_cap = crate::gh_shim::read_contract::MAX_READ_REPLY_BYTES;
    let wire_cap = max_encoded_reply_bytes(body_cap) as u64;

    // Lengths over the wire cap are refused from the header alone.
    for claimed in [wire_cap + 1, u64::MAX] {
        let framed = framed_header(claimed);
        let expected = format!("{claimed} bytes; cap is {wire_cap} bytes");
        let (result, volume, largest) = count_bytes_and_largest(|| {
            let mut cursor: &[u8] = &framed;
            runtime.block_on(read_reply(&mut cursor, body_cap))
        });
        let error = result.unwrap_err();
        assert!(error.contains(&expected), "{error}");
        assert!(
            largest < 4_096 && volume < 16_384,
            "over-cap claim of {claimed} bytes must not allocate a payload buffer: volume={volume} largest={largest}"
        );
    }

    // Even a length *under* the wire cap must not be reserved from a claim:
    // here the peer sends no chunk at all before closing.
    let claimed = wire_cap / 2;
    assert!(claimed > crate::gh_shim::read_contract::MAX_READ_REPLY_BYTES);
    let framed = framed_header(claimed);
    let (result, volume, largest) = count_bytes_and_largest(|| {
        let mut cursor: &[u8] = &framed;
        runtime.block_on(read_reply(&mut cursor, body_cap))
    });
    let error = result.unwrap_err();
    assert!(error.contains("reply chunk failed"), "{error}");
    assert!(
        largest < 4_096 && volume < 65_536,
        "unfulfilled claim of {claimed} bytes must not preallocate: volume={volume} largest={largest}"
    );
}

#[test]
fn gh_shim_broker_operation_reply_body_cap_matches_request_kind() {
    let read_cap = crate::gh_shim::read_contract::MAX_READ_REPLY_BYTES;
    let log_cap = crate::gh_shim::read_contract::MAX_JOB_LOG_BYTES;
    assert_eq!(
        operation_reply_body_cap(&Operation::SessionContext),
        read_cap
    );
    assert_eq!(operation_reply_body_cap(&read("cortexkit/aft")), read_cap);
    for action in [
        "github.repo.get",
        "github.search.code",
        "github.search.issues",
    ] {
        let args = if action == "github.repo.get" {
            json!({"path":""})
        } else {
            json!({"q":"term"})
        };
        let operation = Operation::ReadRequest {
            request: serde_json::from_value(json!({
                "action":action, "repository":"cortexkit/aft", "args":args
            }))
            .unwrap(),
        };
        assert_eq!(operation_reply_body_cap(&operation), read_cap, "{action}");
    }
    let log = Operation::ReadRequest {
        request: serde_json::from_value(json!({
            "action":"github.actions.job_log", "repository":"cortexkit/aft",
            "args":{"job_id":7}
        }))
        .unwrap(),
    };
    assert_eq!(operation_reply_body_cap(&log), log_cap);
}
