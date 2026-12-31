//! The minimum service contract for a module connection.

use super::*;
use cortexkit_causes::Causes;
use subc_protocol::session::HealthAnswer;
use subc_transport::read_frame;

mod advertisement;
use advertisement::{REQUIRED_OPS, SETTINGS_CAPABILITIES};

#[cfg(test)]
pub(super) use crate::service_startup::supported_service_ack;

pub(super) fn missing(ack: &ModuleHelloAckBody, manage_settings: bool) -> Vec<&'static str> {
    let operations = REQUIRED_OPS
        .iter()
        .copied()
        .filter(|op| !ack.subc_ops.iter().any(|offered| offered == op));
    let capabilities = SETTINGS_CAPABILITIES.iter().copied().filter(|capability| {
        manage_settings
            && !ack
                .subc_capabilities
                .iter()
                .any(|offered| offered == capability)
    });
    operations.chain(capabilities).collect()
}

fn health_answer(missing: &[&str]) -> HealthAnswer {
    HealthAnswer::new(HealthReport {
        status: HealthStatus::Degraded,
        detail: Some(format!(
            "The CortexKit service does not advertise: {}.",
            missing.join(", ")
        )),
        metrics: None,
        summary: Some(health::summary::Reason::CortexKitTooOld.text().into()),
    })
    .with_causes(Some(Causes::from(health::causes::make(
        health::causes::CORTEX_KIT_TOO_OLD,
    ))))
}

/// Keep the registration alive for health checks, without starting workers or
/// sending any catalog update. A new connection will check its own ACK.
pub(super) async fn serve_not_ready(
    read: &mut (impl AsyncRead + Unpin),
    write: &mut (impl AsyncWrite + Unpin),
    missing: &[&str],
) -> Result<ModuleLoopExit, SubcError> {
    tracing::warn!(missing = %missing.join(", "), "AFT needs a newer CortexKit service; update it with `ck upgrade`");
    let answer = serde_json::to_vec(&health_answer(missing)).map_err(SubcError::Json)?;
    while let Some(frame) = read_frame(read).await.map_err(SubcError::FrameIo)? {
        if frame.header.channel == 0
            && frame.header.epoch == 0
            && frame.header.ty == FrameType::Goodbye
        {
            return Ok(ModuleLoopExit::Graceful);
        }
        if let Some(reply) = pre_ready_control_reply(&frame, || Ok(answer.clone()))? {
            write_frame(write, &reply)
                .await
                .map_err(SubcError::FrameIo)?;
        }
    }
    Ok(ModuleLoopExit::ConnectionLost)
}

pub(super) fn pre_ready_control_reply(
    frame: &Frame,
    health_body: impl FnOnce() -> Result<Vec<u8>, SubcError>,
) -> Result<Option<Frame>, SubcError> {
    let (kind, body) = match frame.header.ty {
        FrameType::Ping if frame.header.channel == 0 => (FrameType::Pong, Vec::new()),
        FrameType::Request => {
            let health_check = frame.header.channel == 0
                && serde_json::from_slice::<Value>(&frame.body)
                    .is_ok_and(|body| body["op"] == MODULE_CONTROL_OP_HEALTH_CHECK);
            if health_check {
                (FrameType::Response, health_body()?)
            } else {
                (
                    FrameType::Error,
                    serde_json::to_vec(&ErrorBody::new("module_warming", "module is warming"))
                        .map_err(SubcError::Json)?,
                )
            }
        }
        _ => return Ok(None),
    };
    Frame::build_with_version(
        frame.header.ver,
        kind,
        frame.header.flags,
        frame.header.channel,
        frame.header.epoch,
        frame.header.corr,
        body,
    )
    .map(Some)
    .map_err(SubcError::FrameBuild)
}

#[cfg(test)]
#[test]
fn service_requirements_check_every_member_and_allow_extras() {
    let ops = [
        "catalog.update",
        "supervisor.agent_commands",
        "scope.describe",
        "scope.watch",
        "operator.confirm",
        "config.edit_note",
    ];
    let caps = [
        "config.gate",
        "config.settings/v1",
        "config.settings.projects/v1",
    ];
    let mut ack = ModuleHelloAckBody {
        subc_ops: ops.map(str::to_owned).into(),
        subc_capabilities: caps.map(str::to_owned).into(),
        ..supported_service_ack()
    };
    assert!(missing(&ack, true).is_empty());
    ack.subc_ops.push("policy_root.get".into());
    ack.subc_capabilities.push("a-future-capability/v1".into());
    assert!(missing(&ack, true).is_empty());
    for op in ops {
        let mut partial = ack.clone();
        partial.subc_ops.retain(|offered| offered != op);
        assert_eq!(missing(&partial, true), [op]);
        assert_eq!(missing(&partial, false), [op]);
    }
    for cap in caps {
        let mut partial = ack.clone();
        partial.subc_capabilities.retain(|offered| offered != cap);
        assert_eq!(missing(&partial, true), [cap]);
        assert!(missing(&partial, false).is_empty());
    }
}

#[cfg(test)]
#[tokio::test]
async fn service_requirements_leave_malformed_ack_handling_to_negotiation() {
    for managed in [false, true] {
        let (module, mut daemon) = tokio::io::duplex(128 * 1024);
        let (mut read, mut write) = tokio::io::split(module);
        let revokes = Default::default();
        let (greeting, ()) = tokio::join!(
            settings::negotiate(&mut read, &mut write, managed, false, &revokes),
            async {
                let hello = read_frame(&mut daemon).await.unwrap().unwrap();
                let ack = Frame::build(
                    FrameType::HelloAck,
                    control_flags(),
                    0,
                    0,
                    hello.header.corr,
                    b"{}".to_vec(),
                )
                .unwrap();
                write_frame(&mut daemon, &ack).await.unwrap();
            }
        );
        if managed {
            assert!(matches!(
                greeting,
                Err(SubcError::UnexpectedFrame {
                    ty: FrameType::HelloAck
                })
            ));
        } else {
            assert!(greeting.unwrap().ack.is_none());
        }
    }
}
