//! A daemon that serves its module list and accepts routes, and nothing more.

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use parking_lot::Mutex;
use serde_json::{json, Value};
use subc_protocol::{Frame, FrameType};
use subc_transport::connection_file::{self, ConnectionInfo, Endpoint};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Notify;

use super::{catalog_reply, consumer_error, old_catalog_reply, server_describe_reply};

const VERSION: &str = "0.39.0";
const KEY: [u8; subc_transport::KEY_LEN] = [0x42; subc_transport::KEY_LEN];
const DAEMON_ID: [u8; subc_transport::DAEMON_ID_LEN] = [0x24; subc_transport::DAEMON_ID_LEN];

/// Records which module each `catalog.list` request names, so that a test can
/// tell whether AFT read the whole list.
#[derive(Default)]
pub struct ListDaemon {
    state: Mutex<State>,
    disconnect: Notify,
    held: Notify,
    release: Notify,
}

#[derive(Default)]
struct State {
    generation: u64,
    modules: Vec<Value>,
    ignore_the_named_module: bool,
    hold_next: bool,
    requests: Vec<Option<String>>,
    opened: Vec<Value>,
}

impl ListDaemon {
    /// Serve on the current runtime and write the file that leads there.
    pub async fn start(connection_file: &Path, modules: Vec<Value>) -> Arc<Self> {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        connection_file::write_atomic(
            connection_file,
            &ConnectionInfo {
                schema: connection_file::SCHEMA_VERSION,
                wire_version: Some(subc_protocol::PROTOCOL_VERSION),
                endpoints: vec![Endpoint {
                    host: "127.0.0.1".into(),
                    port: listener.local_addr().unwrap().port(),
                }],
                key: KEY.to_vec(),
                daemon_id: DAEMON_ID,
                pid: std::process::id(),
                daemon_ver: VERSION.into(),
            },
        )
        .unwrap();
        let daemon = Arc::new(Self::default());
        daemon.publish(modules);
        let serving = Arc::clone(&daemon);
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let serving = Arc::clone(&serving);
                tokio::spawn(async move {
                    tokio::select! {
                        () = serving.connection(stream) => {},
                        () = serving.disconnect.notified() => {},
                    }
                });
            }
        });
        daemon
    }

    /// Change the list, as the daemon does when a module comes, goes or changes.
    pub fn publish(&self, modules: Vec<Value>) {
        let mut state = self.state.lock();
        state.modules = modules;
        state.generation += 1;
    }

    /// Change the list under the same number, as a restarted daemon can.
    pub fn replace_modules(&self, modules: Vec<Value>) {
        self.state.lock().modules = modules;
    }

    /// From now on answer every request with the whole list, as a daemon does
    /// that knows neither `module_id` nor `catalog_complete`.
    pub fn ignore_the_named_module(&self) {
        self.state.lock().ignore_the_named_module = true;
    }

    /// Hold the answer to the next `catalog.list` until [`Self::release`].
    pub fn hold_next(&self) {
        self.state.lock().hold_next = true;
    }

    /// Wait until an answer is held.
    pub async fn held(&self) {
        self.held.notified().await;
    }

    pub fn release(&self) {
        self.release.notify_one();
    }

    /// Close one open connection.
    pub fn disconnect(&self) {
        self.disconnect.notify_one();
    }

    /// The modules that the `catalog.list` requests named since the last call.
    pub fn requests(&self) -> Vec<Option<String>> {
        std::mem::take(&mut self.state.lock().requests)
    }

    /// The target of every opened route.
    pub fn opened(&self) -> Vec<Value> {
        self.state.lock().opened.clone()
    }

    async fn connection(&self, mut stream: TcpStream) {
        let authenticated = subc_transport::authenticate_server(
            &mut stream,
            &KEY,
            &DAEMON_ID,
            VERSION,
            Duration::from_secs(30),
        )
        .await;
        if authenticated.is_err() {
            return;
        }
        while let Ok(Some(frame)) = subc_transport::read_frame(&mut stream).await {
            if frame.header.ty != FrameType::Request {
                continue;
            }
            let reply = match server_describe_reply(&frame) {
                Some(reply) => reply,
                None => self.reply(&frame).await,
            };
            if subc_transport::write_frame(&mut stream, &reply)
                .await
                .is_err()
            {
                return;
            }
        }
    }

    async fn reply(&self, frame: &Frame) -> Frame {
        let request: Value = serde_json::from_slice(&frame.body).unwrap_or_default();
        let body = match request["op"].as_str() {
            Some("catalog.list") => self.list(&request).await,
            Some("route.open") => {
                let mut state = self.state.lock();
                state.opened.push(request["target"].clone());
                json!({"op":"route.open", "route_channel":state.opened.len(), "route_epoch":1})
            }
            _ => return consumer_error(frame, "unknown_op"),
        };
        Frame::build_with_version(
            frame.header.ver,
            FrameType::Response,
            frame.header.flags,
            0,
            0,
            frame.header.corr,
            serde_json::to_vec(&body).unwrap(),
        )
        .unwrap()
    }

    async fn list(&self, request: &Value) -> Value {
        let hold = {
            let mut state = self.state.lock();
            state
                .requests
                .push(request["module_id"].as_str().map(str::to_owned));
            std::mem::take(&mut state.hold_next)
        };
        if hold {
            self.held.notify_one();
            self.release.notified().await;
        }
        let state = self.state.lock();
        let modules = Value::from(state.modules.clone());
        if state.ignore_the_named_module {
            old_catalog_reply(state.generation, &modules)
        } else {
            catalog_reply(request, state.generation, &modules)
        }
    }
}
