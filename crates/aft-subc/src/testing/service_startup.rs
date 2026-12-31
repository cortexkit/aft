use std::time::Duration;

use serde_json::Value;
use subc_protocol::{Frame, FrameType, ModuleHelloAckBody, ModuleHelloBody, PROTOCOL_VERSION};
use subc_transport::{read_frame, write_frame};
use tokio::io::{AsyncRead, AsyncWrite};

#[path = "../subc/service_requirements/advertisement.rs"]
mod advertisement;
#[path = "service_startup/responder.rs"]
mod responder;

pub use responder::ServiceResponder;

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
    initial_settings(io, &mut ServiceResponder::default()).await;
}

async fn initial_settings(
    io: &mut (impl AsyncRead + AsyncWrite + Unpin),
    service: &mut ServiceResponder,
) {
    let (declare, _) = request(io, service, "config.declare").await;
    reply(io, service.response(&declare, &[]).unwrap()).await;
    let (get, _) = request(io, service, "config.get").await;
    reply(io, service.response(&get, &[]).unwrap()).await;
    let (catalog, body) = request(io, service, "catalog.update").await;
    assert_eq!(body["ready"], false);
    reply(io, service.response(&catalog, &[]).unwrap()).await;
}

/// Complete the startup of a fixture that sent an ACK for a supported service.
/// Settings-specific tests can instead provide their own settings view and readiness ACKs.
pub async fn finish_service_startup(
    io: &mut (impl AsyncRead + AsyncWrite + Unpin),
    hello: &Frame,
) -> u64 {
    finish_service_startup_with(io, hello, &mut ServiceResponder::default()).await
}

/// Complete startup and retain the same responder for the rest of the connection.
pub async fn finish_service_startup_with(
    io: &mut (impl AsyncRead + AsyncWrite + Unpin),
    hello: &Frame,
    service: &mut ServiceResponder,
) -> u64 {
    let hello: ModuleHelloBody = serde_json::from_slice(&hello.body).expect("module HELLO");
    let managed = hello
        .control_ops
        .iter()
        .flatten()
        .any(|op| op == "config.review");
    if managed {
        initial_settings(io, service).await;
    }
    let (ready, body) = request(io, service, "catalog.update").await;
    assert_eq!(body["ready"], true);
    reply(io, service.response(&ready, &[]).unwrap()).await;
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
                    if let Some(response) = service.response(&frame, &[]) {
                        reply(io, response).await;
                    }
                }
            }
        })
        .await
        .expect("settings readiness ACK timed out");
    }
    ready.header.corr
}

async fn request(
    io: &mut (impl AsyncRead + AsyncWrite + Unpin),
    service: &mut ServiceResponder,
    op: &str,
) -> (Frame, Value) {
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
            if let Some(response) = service.response(&frame, &[]) {
                reply(io, response).await;
            }
        }
    })
    .await
    .unwrap_or_else(|_| panic!("module did not send {op}"))
}

async fn reply(io: &mut (impl AsyncWrite + Unpin), frame: Frame) {
    write_frame(io, &frame)
        .await
        .expect("fixture service reply");
}
