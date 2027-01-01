use super::*;
use serde_json::{json, Value};
use std::sync::Mutex;

// ---------------------------------------------------------------------------
// The production transport against a fake subc daemon, over real subc framing.

/// What the fake daemon does beyond opening routes and echoing a completed
/// reply to every request.
#[derive(Clone, Default)]
pub(super) struct DaemonScript {
    pub(super) reply: Option<Arc<dyn Fn(&Value, Option<&Value>) -> Value + Send + Sync>>,
    pub(super) silence_describe: bool,
    pub(super) scoped_open_pause: Option<Arc<LeaseTestPause>>,
    /// Refuse every route.open that carries a scope with this code.
    pub(super) refuse_scoped_opens: Option<String>,
    /// Before writing each scoped route.open refusal, wait this long in real
    /// time, as a slow runner would. The wait runs on a blocking thread, so
    /// it neither stalls the runtime nor moves a paused test clock.
    pub(super) scoped_refusal_delay: Option<std::time::Duration>,
    /// After each scoped route.open refusal, push a channel-0 notice with op
    /// `test.route_open_refused`. The client reads one connection's frames in
    /// order and hands each refusal to its waiting route open as it reads it,
    /// so a test that receives this notice from `SubcConsumer::control_pushes`
    /// knows the client already holds the refusal sent just before it.
    pub(super) announce_scoped_refusals: bool,
    /// After answering the first request on a scoped route, push a
    /// `route.closed` for plexus with reason `scope_ended`, and refuse every
    /// later scoped route.open with `scope_ended`, as the daemon does once a
    /// scope is removed.
    pub(super) end_scope_after_first_write: bool,
    /// Hold the reply to the first request until a second request arrives.
    pub(super) hold_first_request: bool,
    /// If set, wait to release the held reply until the second call has finished.
    pub(super) held_reply_release: Option<Arc<tokio::sync::Notify>>,
    pub(super) first_reply_pause: Option<Arc<FirstReplyPause>>,
    /// Serve `catalog.list` and `catalog.watch` from this `(generation,
    /// modules)`. A change is pushed to the watch with the next frame the
    /// client sends, because this loop writes only after it read one.
    pub(super) catalog: Option<Arc<Mutex<(u64, Value)>>>,
    /// Answer `catalog.list` with every module, whichever one the client names,
    /// as an older daemon does.
    pub(super) whole_lists_only: bool,
}

#[derive(Default)]
pub(crate) struct FirstReplyPause {
    pub(crate) received: tokio::sync::Notify,
    pub(crate) release: tokio::sync::Notify,
    pub(crate) attempted: tokio::sync::Notify,
}

#[cfg(test)]
pub(crate) struct ManualSocketClock {
    _release: std::sync::mpsc::Sender<()>,
    watchdog: tokio::sync::oneshot::Receiver<()>,
}

#[cfg(test)]
impl ManualSocketClock {
    pub(crate) fn new() -> Self {
        tokio::time::pause();
        // Tokio auto-advances a paused clock while the runtime waits for socket
        // I/O. A blocking task prevents those jumps, so only the test advances
        // time. The watchdog uses real time and fails rather than deciding the
        // order of a socket event and a deadline.
        let (_release, held) = std::sync::mpsc::channel::<()>();
        let (expired, watchdog) = tokio::sync::oneshot::channel();
        let _ = tokio::task::spawn_blocking(move || {
            if held.recv_timeout(Duration::from_secs(30))
                == Err(std::sync::mpsc::RecvTimeoutError::Timeout)
            {
                let _ = expired.send(());
                // Keep the clock frozen until the test observes the watchdog.
                let _ = held.recv();
            }
        });
        Self { _release, watchdog }
    }

    pub(crate) async fn wait<F: std::future::Future>(&mut self, work: F) -> F::Output {
        tokio::select! {
            biased;
            _ = &mut self.watchdog => panic!("the fake daemon test stopped making progress"),
            result = work => result,
        }
    }
}

#[cfg(test)]
impl Drop for ManualSocketClock {
    fn drop(&mut self) {
        tokio::time::resume();
    }
}

/// Everything the fake daemon was sent.
#[derive(Default)]
pub(super) struct DaemonLog {
    /// Every route.open body, refused ones included.
    pub(super) opens: Vec<Value>,
    /// The channel of every route the client closed.
    pub(super) closes: Vec<Value>,
    /// Every request body sent on an open route.
    pub(super) requests: Vec<Value>,
    pub(super) request_channels: Vec<u16>,
    pub(super) connections_closed: usize,
    /// The body of every `catalog.list` request.
    pub(super) catalog_lists: Vec<Value>,
}

struct DaemonConnection(Arc<Mutex<DaemonLog>>);

impl Drop for DaemonConnection {
    fn drop(&mut self) {
        self.0.lock().unwrap().connections_closed += 1;
    }
}

pub struct FakeDaemon {
    pub(super) log: Arc<Mutex<DaemonLog>>,
    pub(super) connection_file: std::path::PathBuf,
    pub(super) _dir: tempfile::TempDir,
    #[cfg(test)]
    route_closed: Arc<tokio::sync::Notify>,
}

impl FakeDaemon {
    pub fn opens(&self) -> Vec<Value> {
        self.log.lock().unwrap().opens.clone()
    }

    /// The routes closed so far, waiting briefly for the client's GOODBYE,
    /// which it sends without waiting for an answer.
    #[cfg(test)]
    pub(super) async fn closes(&self, expected: usize) -> Vec<Value> {
        let _ = tokio::time::timeout(Duration::from_secs(30), async {
            while self.log.lock().unwrap().closes.len() < expected {
                self.route_closed.notified().await;
            }
        })
        .await;
        self.log.lock().unwrap().closes.clone()
    }

    pub fn requests(&self) -> Vec<Value> {
        self.log.lock().unwrap().requests.clone()
    }

    pub async fn transport(&self) -> SubcRelayTransport {
        self.transport_with_deadline(None).await
    }

    pub(super) async fn transport_with_deadline(
        &self,
        route_open_deadline: Option<std::time::Duration>,
    ) -> SubcRelayTransport {
        SubcRelayTransport::with_consumer(self.consumer().await, route_open_deadline)
    }

    pub(super) async fn consumer(&self) -> subc_client_rs::SubcConsumer {
        subc_client_rs::SubcConsumer::connect(
            &self.connection_file,
            subc_client_rs::ConsumerOptions {
                call_timeout: std::time::Duration::from_secs(5),
                ..subc_client_rs::ConsumerOptions::default()
            },
        )
        .await
        .expect("the fake daemon accepts the relay's connection")
    }
}

/// Serve one subc connection per accept on the current runtime, as `script`
/// says, recording what arrives.
pub(super) async fn fake_daemon(script: DaemonScript) -> FakeDaemon {
    use subc_protocol::{Flags, Frame, FrameType, ModuleHelloAckBody, Priority, PROTOCOL_VERSION};
    use subc_transport::connection_file::{self, ConnectionInfo, Endpoint, SCHEMA_VERSION};

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let key = vec![0x42; subc_transport::KEY_LEN];
    let daemon_id = [0x24; subc_transport::DAEMON_ID_LEN];
    let log = Arc::new(Mutex::new(DaemonLog::default()));
    let server_log = Arc::clone(&log);
    #[cfg(test)]
    let route_closed = Arc::new(tokio::sync::Notify::new());
    #[cfg(test)]
    let server_route_closed = route_closed.clone();
    let server_key = key.clone();
    tokio::spawn(async move {
        let flags = Flags::new(false, Priority::Passive, false);
        while let Ok((mut stream, _)) = listener.accept().await {
            let key = server_key.clone();
            let log = Arc::clone(&server_log);
            let script = script.clone();
            #[cfg(test)]
            let route_closed = server_route_closed.clone();
            tokio::spawn(async move {
                let _connection = DaemonConnection(log.clone());
                if subc_transport::authenticate_server(
                    &mut stream,
                    &key,
                    &daemon_id,
                    "0.39.0",
                    std::time::Duration::from_secs(30),
                )
                .await
                .is_err()
                {
                    return;
                }
                let mut next_channel: u16 = 40;
                let mut scoped_channels = Vec::new();
                let mut route_scopes = std::collections::HashMap::new();
                let mut scope_ended = false;
                let mut held = None;
                let mut watch: Option<(u64, u64)> = None;
                let mut deferred = Vec::new();
                while let Ok(Some(frame)) = aft_base::subc_fake::read_frame(&mut stream).await {
                    let header = frame.header;
                    let mut replies = Vec::new();
                    let mut reply_pause = None;
                    match header.ty {
                        FrameType::Hello => replies.push(
                            Frame::build(
                                FrameType::HelloAck,
                                flags,
                                0,
                                0,
                                header.corr,
                                serde_json::to_vec(&ModuleHelloAckBody {
                                    negotiated_ver: PROTOCOL_VERSION,
                                    subc_ops: Vec::new(),
                                    subc_capabilities: Vec::new(),
                                    storage: None,
                                    machine_id: None,
                                    resume_token: None,
                                })
                                .unwrap(),
                            )
                            .unwrap(),
                        ),
                        FrameType::Request => {
                            let body: Value =
                                serde_json::from_slice(&frame.body).unwrap_or(Value::Null);
                            let respond = |response: Value| {
                                Frame::build_with_version(
                                    header.ver,
                                    FrameType::Response,
                                    header.flags,
                                    header.channel,
                                    header.epoch,
                                    header.corr,
                                    serde_json::to_vec(&response).unwrap(),
                                )
                                .unwrap()
                            };
                            if header.channel != 0 {
                                let scoped = scoped_channels.contains(&header.channel);
                                let seen = {
                                    let mut log = log.lock().unwrap();
                                    log.requests.push(body.clone());
                                    log.request_channels.push(header.channel);
                                    log.requests.len()
                                };
                                if script.silence_describe && body["name"] == "role.describe" {
                                    continue;
                                }
                                let response = script.reply.as_ref().map(|reply| reply(&body,route_scopes.get(&header.channel)))
                                    .unwrap_or_else(|| json!({"repo_binding_generation":1,"result":{"status":"completed"}}));
                                let reply = respond(response);
                                if script.hold_first_request && seen == 1 {
                                    held = Some(reply);
                                    continue;
                                }
                                if seen == 1 {
                                    reply_pause = script.first_reply_pause.as_ref();
                                }
                                replies.push(reply);
                                if let Some(first) = held.take() {
                                    deferred.push(first);
                                }
                                if script.end_scope_after_first_write
                                    && scoped
                                    && !scope_ended
                                    && body["arguments"]["op"] == "bot_request"
                                {
                                    scope_ended = true;
                                    replies.push(
                                        Frame::build(
                                            FrameType::Push,
                                            flags,
                                            0,
                                            0,
                                            0,
                                            serde_json::to_vec(&json!({
                                                "op": "route.closed",
                                                "module_id": PLEXUS_MODULE_ID,
                                                "reason": "scope_ended",
                                                "drained": false,
                                                "abandoned": 0,
                                                "excluded_subscriptions": 0,
                                            }))
                                            .unwrap(),
                                        )
                                        .unwrap(),
                                    );
                                }
                            } else {
                                match body.get("op").and_then(Value::as_str) {
                                    Some("route.open") => {
                                        log.lock().unwrap().opens.push(body.clone());
                                        let scoped =
                                            body.get("scope").is_some_and(|s| !s.is_null());
                                        let refusal =
                                            script.refuse_scoped_opens.clone().or_else(|| {
                                                scope_ended.then(|| "scope_ended".to_string())
                                            });
                                        match refusal.as_deref() {
                                            Some(code) if scoped => {
                                                if let Some(delay) = script.scoped_refusal_delay {
                                                    let _ =
                                                        tokio::task::spawn_blocking(move || {
                                                            std::thread::sleep(delay)
                                                        })
                                                        .await;
                                                }
                                                replies.push(
                                                    Frame::build(
                                                        FrameType::Error,
                                                        flags,
                                                        0,
                                                        0,
                                                        header.corr,
                                                        serde_json::to_vec(
                                                            &subc_protocol::ErrorBody::new(
                                                                code,
                                                                "refused by the fake daemon",
                                                            ),
                                                        )
                                                        .unwrap(),
                                                    )
                                                    .unwrap(),
                                                );
                                                if script.announce_scoped_refusals {
                                                    replies.push(
                                                        Frame::build(
                                                            FrameType::Push,
                                                            flags,
                                                            0,
                                                            0,
                                                            0,
                                                            serde_json::to_vec(&json!({
                                                                "op": "test.route_open_refused",
                                                                "code": code,
                                                            }))
                                                            .unwrap(),
                                                        )
                                                        .unwrap(),
                                                    );
                                                }
                                            }
                                            _ => {
                                                if scoped {
                                                    if let Some(pause) = &script.scoped_open_pause {
                                                        pause.acquired.notify_one();
                                                        pause.resume.notified().await;
                                                    }
                                                }
                                                next_channel += 1;
                                                if scoped {
                                                    scoped_channels.push(next_channel);
                                                    route_scopes.insert(
                                                        next_channel,
                                                        body["scope"].clone(),
                                                    );
                                                }
                                                replies.push(respond(json!({
                                                    "op": "route.open",
                                                    "route_channel": next_channel,
                                                    "route_epoch": 1,
                                                })));
                                            }
                                        }
                                    }
                                    Some("catalog.list") if script.catalog.is_some() => {
                                        let catalog = script.catalog.as_ref().unwrap();
                                        let (generation, modules) = catalog.lock().unwrap().clone();
                                        log.lock().unwrap().catalog_lists.push(body.clone());
                                        replies.push(respond(if script.whole_lists_only {
                                            aft_base::subc_fake::old_catalog_reply(
                                                generation, &modules,
                                            )
                                        } else {
                                            aft_base::subc_fake::catalog_reply(
                                                &body, generation, &modules,
                                            )
                                        }));
                                    }
                                    Some("catalog.watch") if script.catalog.is_some() => {
                                        watch = Some((header.corr, 0));
                                    }
                                    _ => {}
                                }
                            }
                        }
                        // The client closes a route by sending a GOODBYE frame on the route's own
                        // channel.
                        FrameType::Goodbye if header.channel != 0 => {
                            log.lock()
                                .unwrap()
                                .closes
                                .push(json!({"channel": header.channel}));
                            #[cfg(test)]
                            route_closed.notify_one();
                        }
                        _ => {}
                    }
                    if let (Some((corr, pushed)), Some(catalog)) = (&mut watch, &script.catalog) {
                        let generation = catalog.lock().unwrap().0;
                        if *pushed != generation {
                            *pushed = generation;
                            replies.push(
                                Frame::build(
                                    FrameType::StreamData,
                                    flags,
                                    0,
                                    0,
                                    *corr,
                                    serde_json::to_vec(&json!({
                                        "op": "catalog.watch",
                                        "generation": generation,
                                    }))
                                    .unwrap(),
                                )
                                .unwrap(),
                            );
                        }
                    }
                    if let Some(pause) = reply_pause {
                        pause.received.notify_one();
                        pause.release.notified().await;
                    }
                    let sent = async {
                        for reply in replies {
                            if subc_transport::write_frame(&mut stream, &reply)
                                .await
                                .is_err()
                            {
                                return false;
                            }
                        }
                        true
                    }
                    .await;
                    if let Some(pause) = reply_pause {
                        pause.attempted.notify_one();
                    }
                    if !sent {
                        return;
                    }
                    for reply in std::mem::take(&mut deferred) {
                        if let Some(release) = &script.held_reply_release {
                            release.notified().await;
                        }
                        if subc_transport::write_frame(&mut stream, &reply)
                            .await
                            .is_err()
                        {
                            return;
                        }
                    }
                }
            });
        }
    });

    let dir = tempfile::tempdir().unwrap();
    let connection_file = dir.path().join("connection.json");
    connection_file::write_atomic(
        &connection_file,
        &ConnectionInfo {
            schema: SCHEMA_VERSION,
            wire_version: Some(PROTOCOL_VERSION),
            endpoints: vec![Endpoint {
                host: "127.0.0.1".to_string(),
                port,
            }],
            key,
            daemon_id,
            pid: std::process::id(),
            // Scope tests must reach route.open, which requires daemon 0.39+.
            daemon_ver: "0.39.0".to_string(),
        },
    )
    .unwrap();
    FakeDaemon {
        log,
        connection_file,
        _dir: dir,
        #[cfg(test)]
        route_closed,
    }
}

#[cfg(all(
    debug_assertions,
    any(target_os = "linux", target_os = "macos", windows)
))]
pub async fn fake_daemon_with_reply(
    reply: Arc<dyn Fn(&Value, Option<&Value>) -> Value + Send + Sync>,
) -> FakeDaemon {
    fake_daemon(DaemonScript {
        reply: Some(reply),
        ..Default::default()
    })
    .await
}
