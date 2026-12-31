use std::time::Duration;

use serde_json::{json, Value};
use subc_client_rs::config::{ConfigGetReply, ConfigStatus, ConfigView};
use subc_protocol::{Frame, FrameType, ModuleHelloAckBody, ModuleHelloBody, PROTOCOL_VERSION};
use subc_transport::{read_frame, write_frame};
use tokio::io::{AsyncRead, AsyncWrite};

#[path = "../subc/service_requirements/advertisement.rs"]
mod advertisement;

pub fn supported_service_ack() -> ModuleHelloAckBody {
    ModuleHelloAckBody {
        negotiated_ver: PROTOCOL_VERSION,
        subc_ops: advertisement::REQUIRED_OPS
            .iter()
            .map(|op| (*op).into())
            .collect(),
        subc_capabilities: advertisement::SETTINGS_CAPABILITIES
            .iter()
            .map(|cap| (*cap).into())
            .collect(),
        storage: None,
        machine_id: None,
        resume_token: None,
    }
}

pub async fn serve_initial_settings(io: &mut (impl AsyncRead + AsyncWrite + Unpin)) {
    let (declare, body) = request(io, "config.declare").await;
    let path = body["user_file"]
        .as_str()
        .expect("declared user settings path");
    let effective = match std::fs::read_to_string(path) {
        Ok(text) => serde_json::from_str(&aft_base::jsonc::strip_jsonc(&text))
            .expect("the fixture user settings must be valid JSONC"),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => json!({}),
        Err(error) => panic!("reading fixture settings {path}: {error}"),
    };
    reply(io, &declare, json!({"op":"config.declare"})).await;
    let (get, _) = request(io, "config.get").await;
    let view = ConfigView::new(
        0,
        effective,
        Default::default(),
        vec![],
        ConfigStatus::Unstamped,
    );
    reply(io, &get, json!(ConfigGetReply::new(Some(view), None))).await;
    let (catalog, body) = request(io, "catalog.update").await;
    assert_eq!(body["ready"], false);
    reply(io, &catalog, json!({"op":"catalog.update"})).await;
}

/// Complete the startup of a fixture that sent an ACK for a supported service.
/// Settings-specific tests can instead provide their own settings view and readiness ACKs.
pub async fn finish_service_startup(
    io: &mut (impl AsyncRead + AsyncWrite + Unpin),
    hello: &Frame,
) -> u64 {
    let hello: ModuleHelloBody = serde_json::from_slice(&hello.body).expect("module HELLO");
    let managed = hello
        .control_ops
        .iter()
        .flatten()
        .any(|op| op == "config.review");
    if managed {
        serve_initial_settings(io).await;
    }
    let (ready, body) = request(io, "catalog.update").await;
    assert_eq!(body["ready"], true);
    reply(io, &ready, json!({"op":"catalog.update"})).await;
    if managed {
        // The readiness task runs separately from the reader. A health check
        // on the regular handler confirms that the ACK opened the settings gate.
        tokio::time::timeout(Duration::from_secs(30), async {
            for corr in (u64::MAX - 100_000).. {
                let probe = Frame::build_with_version(
                    ready.header.ver,
                    FrameType::Request,
                    ready.header.flags,
                    0,
                    0,
                    corr,
                    br#"{"op":"health.check"}"#.to_vec(),
                )
                .unwrap();
                write_frame(io, &probe)
                    .await
                    .expect("readiness health request");
                loop {
                    let frame = read_frame(io)
                        .await
                        .expect("readiness health response")
                        .expect("module closed before ready");
                    if frame.header.ty == FrameType::Response && frame.header.corr == corr {
                        let health: Value = serde_json::from_slice(&frame.body).unwrap();
                        if health["metrics"].get("root_count").is_some() {
                            return;
                        }
                        break;
                    }
                }
            }
        })
        .await
        .expect("settings readiness ACK timed out");
    }
    ready.header.corr
}

async fn request(io: &mut (impl AsyncRead + Unpin), op: &str) -> (Frame, Value) {
    tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            let frame = read_frame(io)
                .await
                .expect("service startup frame")
                .expect("module closed during startup");
            if frame.header.ty == FrameType::Request && frame.header.channel == 0 {
                let body: Value = serde_json::from_slice(&frame.body).unwrap();
                if body["op"] == op {
                    return (frame, body);
                }
            }
        }
    })
    .await
    .unwrap_or_else(|_| panic!("module did not send {op}"))
}

async fn reply(io: &mut (impl AsyncWrite + Unpin), request: &Frame, body: Value) {
    let header = &request.header;
    let frame = Frame::build_with_version(
        header.ver,
        FrameType::Response,
        header.flags,
        header.channel,
        header.epoch,
        header.corr,
        serde_json::to_vec(&body).unwrap(),
    )
    .unwrap();
    write_frame(io, &frame)
        .await
        .expect("service startup reply");
}
