use std::cell::RefCell;
use std::collections::HashMap;
use std::net::SocketAddr;

use aft_subc::testing::{finish_service_startup_with, ServiceResponder};
use subc_protocol::{Frame, FrameType};
use subc_transport::{read_frame, write_frame, FrameIoError};
use tokio::net::TcpStream;

pub(crate) struct Peer {
    responder: ServiceResponder,
    manual_ops: Vec<String>,
}

impl Peer {
    pub(crate) fn observe_bind(&mut self, frame: &Frame) {
        if frame.header.ty == FrameType::Request && frame.header.channel == 0 {
            if let Ok(body) = serde_json::from_slice(&frame.body) {
                self.responder.observe_bind(&body);
            }
        }
    }

    pub(crate) fn response(&mut self, frame: &Frame) -> Option<Frame> {
        let manual: Vec<_> = self.manual_ops.iter().map(String::as_str).collect();
        self.responder.response(frame, &manual)
    }

    pub(crate) fn cancel_watch(&mut self, frame: &Frame) -> bool {
        self.responder.cancel_watch(frame)
    }
}

// Socket fixtures run on their own current-thread runtimes. Key by the remote
// address so a driver can open a replacement connection.
thread_local! {
    static PEERS: RefCell<HashMap<SocketAddr, Peer>> = RefCell::default();
}

pub(crate) async fn finish_startup(stream: &mut TcpStream, hello: &Frame, manual_ops: &[&str]) {
    let mut responder = ServiceResponder::default();
    if manual_ops.contains(&"scope.describe") {
        // A healthy watch would suppress the polling these callers drive.
        responder = responder.with_scope_watch_exhausted();
    }
    finish_service_startup_with(stream, hello, &mut responder).await;
    register(stream, responder, manual_ops);
}

pub(crate) fn register(stream: &TcpStream, responder: ServiceResponder, manual_ops: &[&str]) {
    PEERS.with_borrow_mut(|peers| {
        peers.insert(
            stream.peer_addr().expect("fixture connection address"),
            Peer {
                responder,
                manual_ops: manual_ops.iter().map(|op| (*op).into()).collect(),
            },
        );
    });
}

pub(crate) fn is_registered(stream: &TcpStream) -> bool {
    with_peer(stream, |_| ()).is_some()
}

pub(crate) fn observe_bind(stream: &TcpStream, frame: &Frame) {
    with_peer(stream, |peer| peer.observe_bind(frame));
}

pub(crate) fn take(stream: &TcpStream) -> Peer {
    let addr = stream.peer_addr().expect("fixture connection address");
    PEERS.with_borrow_mut(|peers| peers.remove(&addr).expect("registered fixture connection"))
}

pub(crate) async fn read_service_frame(
    stream: &mut TcpStream,
) -> Result<Option<Frame>, FrameIoError> {
    while let Some(frame) = read_frame(stream).await? {
        if with_peer(stream, |peer| peer.cancel_watch(&frame)) == Some(true) {
            continue;
        }
        let response = with_peer(stream, |peer| peer.response(&frame)).flatten();
        if let Some(response) = response {
            write_frame(stream, &response).await?;
        } else {
            return Ok(Some(frame));
        }
    }
    Ok(None)
}

/// A driver that waits for configure to enter a gate must first let a deferred
/// bind fetch its settings view.
pub(crate) async fn serve_project_config(stream: &mut TcpStream) {
    serve_until(stream, |body| {
        body["op"] == "config.get" && body["project_id"].is_string()
    })
    .await;
}

pub(crate) async fn publish_user_config(stream: &mut TcpStream) {
    publish_user_config_change(stream, |service| service.settings_changed(None)).await;
}

pub(crate) async fn publish_user_config_requiring_restart(stream: &mut TcpStream) {
    publish_user_config_change(
        stream,
        ServiceResponder::user_settings_changed_requiring_restart,
    )
    .await;
}

async fn publish_user_config_change(
    stream: &mut TcpStream,
    change: impl FnOnce(&mut ServiceResponder) -> Frame,
) {
    let change =
        with_peer(stream, |peer| change(&mut peer.responder)).expect("registered settings peer");
    write_frame(stream, &change).await.unwrap();
    serve_until(stream, |body| body["op"] == "config.applied").await;
}

async fn serve_until(stream: &mut TcpStream, received: impl Fn(&serde_json::Value) -> bool) {
    tokio::time::timeout(std::time::Duration::from_secs(30), async {
        loop {
            let frame = read_frame(stream).await.unwrap().expect("settings request");
            if frame.header.ty == FrameType::Push
                || with_peer(stream, |peer| peer.cancel_watch(&frame)) == Some(true)
            {
                continue;
            }
            let body: serde_json::Value = serde_json::from_slice(&frame.body).unwrap();
            let reply = with_peer(stream, |peer| peer.response(&frame))
                .flatten()
                .unwrap_or_else(|| panic!("expected a service request, got {body}"));
            write_frame(stream, &reply).await.unwrap();
            if received(&body) {
                return;
            }
        }
    })
    .await
    .expect("module did not finish its settings request");
}

fn with_peer<T>(stream: &TcpStream, visit: impl FnOnce(&mut Peer) -> T) -> Option<T> {
    let addr = stream.peer_addr().ok()?;
    PEERS.with_borrow_mut(|peers| peers.get_mut(&addr).map(visit))
}
