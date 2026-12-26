//! Compatibility plumbing shared by framed fake subc daemons.

use subc_protocol::{Frame, FrameType};
use tokio::io::{AsyncRead, AsyncWrite};

mod list_daemon;
pub use list_daemon::ListDaemon;

/// These daemons have no bus module. Refuse `ckbus` discovery requests while
/// preserving their correlation, leaving other route opens for the test's assertions.
pub fn ckbus_route_refusal(request: &Frame) -> Option<Frame> {
    if request.header.ty != FrameType::Request || request.header.channel != 0 {
        return None;
    }
    let body: serde_json::Value = serde_json::from_slice(&request.body).ok()?;
    if body["op"] != "route.open"
        || body["target"] != serde_json::json!({"kind": "management_surface", "module_id": "ckbus"})
    {
        return None;
    }
    Some(consumer_error(request, "target_unavailable"))
}

fn consumer_error(request: &Frame, code: &str) -> Frame {
    Frame::build_with_version(
        request.header.ver,
        FrameType::Error,
        request.header.flags,
        request.header.channel,
        request.header.epoch,
        request.header.corr,
        serde_json::to_vec(&serde_json::json!({"code": code, "message": code})).unwrap(),
    )
    .unwrap()
}

/// Serve an auxiliary consumer without advertising optional modules or catalog
/// watches. Keep the connection alive after a refused route open, as subc does.
pub async fn serve_without_modules(mut stream: tokio::net::TcpStream, mut request: Frame) {
    loop {
        if request.header.ty == FrameType::Goodbye {
            return;
        }
        let reply = server_describe_reply(&request)
            .or_else(|| ckbus_route_refusal(&request))
            .unwrap_or_else(|| {
                let body: serde_json::Value =
                    serde_json::from_slice(&request.body).unwrap_or_default();
                if request.header.ty == FrameType::Request
                    && request.header.channel == 0
                    && body["op"] == "route.open"
                {
                    consumer_error(&request, "target_unavailable")
                } else {
                    consumer_error(&request, "unknown_op")
                }
            });
        if subc_transport::write_frame(&mut stream, &reply)
            .await
            .is_err()
        {
            return;
        }
        match subc_transport::read_frame(&mut stream).await {
            Ok(Some(frame)) => request = frame,
            _ => return,
        }
    }
}

/// Answer the SDK's advisory probe without advertising new features: these
/// fakes implement neither reason-bearing route closes nor other optional
/// daemon capabilities, and must keep exercising the legacy route behavior.
pub fn server_describe_reply(request: &Frame) -> Option<Frame> {
    if request.header.ty != FrameType::Request || request.header.channel != 0 {
        return None;
    }
    let body: serde_json::Value = serde_json::from_slice(&request.body).ok()?;
    if body["op"] != "server.describe" {
        return None;
    }
    Some(
        Frame::build_with_version(
            request.header.ver,
            FrameType::Response,
            request.header.flags,
            request.header.channel,
            request.header.epoch,
            request.header.corr,
            serde_json::to_vec(&serde_json::json!({
                "op": "server.describe", "protocol_ver": 2,
                "subc_ops": [], "capabilities": [], "connected_clients": 1,
            }))
            .unwrap(),
        )
        .unwrap(),
    )
}

/// Answer `catalog.list` as the daemon does: a request that names a module gets
/// that module alone, and every answer carries the generation of the whole list.
pub fn catalog_reply(
    request: &serde_json::Value,
    generation: u64,
    modules: &serde_json::Value,
) -> serde_json::Value {
    let mut listed = modules.as_array().cloned().unwrap_or_default();
    if let Some(wanted) = request.get("module_id") {
        listed.retain(|module| module["module_id"] == *wanted);
    }
    serde_json::json!({
        "op": "catalog.list", "generation": generation, "modules": listed,
        "subc_ops": ["catalog.list", "route.open"], "catalog_complete": true,
    })
}

/// Answer `catalog.list` as a daemon does that knows neither `module_id` nor
/// `catalog_complete`: always with the whole list.
pub fn old_catalog_reply(generation: u64, modules: &serde_json::Value) -> serde_json::Value {
    serde_json::json!({
        "op": "catalog.list", "generation": generation, "modules": modules,
        "subc_ops": ["catalog.list", "route.open"],
    })
}

/// Read the next scripted frame, answering advisory probes along the way so
/// exact assertions about application requests remain unchanged.
pub async fn read_frame<S>(stream: &mut S) -> Result<Option<Frame>, subc_transport::FrameIoError>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    loop {
        let Some(frame) = subc_transport::read_frame(stream).await? else {
            return Ok(None);
        };
        if let Some(reply) = server_describe_reply(&frame) {
            subc_transport::write_frame(stream, &reply).await?;
        } else {
            return Ok(Some(frame));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn auxiliary_consumer_stays_connected_after_refused_routes() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut consumer = tokio::net::TcpStream::connect(listener.local_addr().unwrap())
            .await
            .unwrap();
        let (stream, _) = listener.accept().await.unwrap();
        let request = Frame::build(
            FrameType::Request,
            subc_protocol::Flags::new(false, subc_protocol::Priority::Interactive, false),
            0,
            0,
            1,
            serde_json::to_vec(&serde_json::json!({
                "op": "route.open",
                "target": {"kind": "management_surface", "module_id": "ckbus"}
            }))
            .unwrap(),
        )
        .unwrap();
        let server = tokio::spawn(serve_without_modules(stream, request.clone()));
        for attempt in 0..2 {
            if attempt > 0 {
                subc_transport::write_frame(&mut consumer, &request)
                    .await
                    .unwrap();
            }
            let reply = tokio::time::timeout(
                std::time::Duration::from_secs(5),
                subc_transport::read_frame(&mut consumer),
            )
            .await
            .unwrap()
            .unwrap()
            .unwrap();
            assert_eq!(reply.header.ty, FrameType::Error);
            assert_eq!(reply.header.corr, 1);
            assert_eq!(
                serde_json::from_slice::<serde_json::Value>(&reply.body).unwrap()["code"],
                "target_unavailable"
            );
        }
        drop(consumer);
        tokio::time::timeout(std::time::Duration::from_secs(30), server)
            .await
            .unwrap()
            .unwrap();
    }

    #[test]
    fn bus_refusal_preserves_correlation_and_does_not_hide_other_route_opens() {
        for module in ["ckbus", "claustrum", "prefrontal"] {
            let request = Frame::build(
                FrameType::Request,
                subc_protocol::Flags::new(false, subc_protocol::Priority::Interactive, false),
                0,
                0,
                73,
                serde_json::to_vec(&serde_json::json!({
                    "op": "route.open",
                    "target": {"kind": "management_surface", "module_id": module}
                }))
                .unwrap(),
            )
            .unwrap();
            let refusal = ckbus_route_refusal(&request);
            if module != "ckbus" {
                assert!(refusal.is_none());
                continue;
            }
            let refusal = refusal.expect("bus module is absent");
            assert_eq!(refusal.header.ty, FrameType::Error);
            assert_eq!(refusal.header.ver, request.header.ver);
            assert_eq!(refusal.header.channel, request.header.channel);
            assert_eq!(refusal.header.epoch, request.header.epoch);
            assert_eq!(refusal.header.corr, request.header.corr);
            assert_eq!(
                serde_json::from_slice::<serde_json::Value>(&refusal.body).unwrap()["code"],
                "target_unavailable"
            );
        }
    }
}
