use std::cell::RefCell;
use std::collections::HashMap;
use std::net::SocketAddr;

use aft_subc::testing::{finish_service_startup_with, ServiceResponder};
use subc_protocol::{Frame, FrameType};
use subc_transport::{read_frame, write_frame, FrameIoError};
use tokio::net::TcpStream;

struct Peer {
    responder: ServiceResponder,
    manual_ops: Vec<String>,
}

// Every bridge driver runs on its own current-thread runtime. Key by the
// remote socket address so a driver can open a replacement connection.
thread_local! {
    static PEERS: RefCell<HashMap<SocketAddr, Peer>> = RefCell::default();
}

pub(super) async fn finish_startup(stream: &mut TcpStream, hello: &Frame, manual_ops: &[&str]) {
    let mut responder = ServiceResponder::default();
    finish_service_startup_with(stream, hello, &mut responder).await;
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

pub(super) fn observe_bind(stream: &TcpStream, frame: &Frame) {
    if frame.header.ty != FrameType::Request || frame.header.channel != 0 {
        return;
    }
    with_peer(stream, |peer| {
        if let Ok(body) = serde_json::from_slice(&frame.body) {
            peer.responder.observe_bind(&body);
        }
    });
}

pub(super) async fn read_service_frame(
    stream: &mut TcpStream,
) -> Result<Option<Frame>, FrameIoError> {
    while let Some(frame) = read_frame(stream).await? {
        let response = with_peer(stream, |peer| {
            let manual: Vec<_> = peer.manual_ops.iter().map(String::as_str).collect();
            peer.responder.response(&frame, &manual)
        })
        .flatten();
        if let Some(response) = response {
            write_frame(stream, &response).await?;
        } else {
            return Ok(Some(frame));
        }
    }
    Ok(None)
}

fn with_peer<T>(stream: &TcpStream, visit: impl FnOnce(&mut Peer) -> T) -> Option<T> {
    let addr = stream.peer_addr().ok()?;
    PEERS.with_borrow_mut(|peers| peers.get_mut(&addr).map(visit))
}
