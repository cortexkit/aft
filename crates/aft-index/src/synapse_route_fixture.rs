use super::*;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Condvar, PoisonError};
use subc_protocol::{Flags, Frame, FrameType, Priority};
use subc_transport::connection_file::{self, ConnectionInfo, Endpoint, SCHEMA_VERSION};

// Protocol 0.34 clients require numeric daemon versions of at least 0.39.0
// before sending project-free opens. This fixture already handles those opens;
// matching version metadata lets its scope and lease behavior be exercised.
const FAKE_DAEMON_VERSION: &str = "0.39.0";

/// What the fake daemon says about one computer's Local AI Engine. A test
/// changes it while the daemon runs, as a download or an install would.
#[derive(Clone)]
pub struct Computer {
    /// The daemon has the Synapse module configured.
    pub installed: bool,
    /// The module is in the daemon's catalog. A configured module can be
    /// missing from it while the daemon starts.
    pub listed: bool,
    pub module_version: &'static str,
    /// The `models.list` reply.
    pub models: Value,
    /// The `models.catalog` reply; `None` for a Synapse without a catalog.
    pub catalog: Option<Value>,
    pub replies: Option<Arc<ScriptedReply>>,
}

pub type ScriptedReply = dyn Fn(&Value) -> Option<Reply> + Send + Sync;

pub enum Reply {
    Response(Value),
    #[cfg(test)]
    RecordedResponse(Vec<u8>),
    #[cfg(all(test, unix))]
    Withhold,
    Error(Value),
    EngineDisconnected,
}

impl Computer {
    /// Synapse without any model. `catalog` lists the embedding models that
    /// can run on the computer, each with its `install_state`.
    pub fn without_models(catalog: Option<&[&str]>) -> Self {
        Self {
            installed: true,
            listed: true,
            module_version: "1",
            models: json!({"result": {"alias_rows": [], "models": [], "module_generation": 1, "table_epoch": 2}}),
            replies: None,
            catalog: catalog.map(|states| {
                let models = states
                    .iter()
                    .map(|state| json!({"id": "qwen3-embedding-0.6b", "task": "embed", "name": "Qwen3 Embedding 0.6B", "download_bytes": 1_203_010_848_u64, "install_state": state}))
                    .collect::<Vec<_>>();
                json!({"result": {"catalog_revision": 2, "models": models}})
            }),
        }
    }

    pub fn without_engine() -> Self {
        Self {
            installed: false,
            listed: false,
            ..Self::without_models(None)
        }
    }

    pub fn with_model() -> Self {
        Self {
            models: json!({"result": {"models": [{"model_id": pause_test_support::MODEL, "default_for_task": "embed", "fingerprint": "pinned", "dims": 2, "recommended_batch": {"rows": 100, "token_budget": 8192}}], "table_epoch": 1}}),
            ..Self::without_models(Some(&["installed"]))
        }
    }

    fn reply(&self, request: &Value) -> Option<Value> {
        if request["op"] == "supervisor.list" {
            let modules = self.installed.then(|| {
                json!({"module_id": "synapse", "state": "starting", "enabled": true, "live": false, "health": "unknown"})
            });
            return Some(
                json!({"op": "supervisor.list", "generation": 1, "modules": modules.into_iter().collect::<Vec<_>>()}),
            );
        }
        match request["method"].as_str()? {
            MODELS_LIST_OPERATION => Some(self.models.clone()),
            MODELS_CATALOG_OPERATION => {
                assert_eq!(request["params"]["task"], "embed");
                Some(self.catalog.clone().unwrap_or_else(
                    || json!({"error": {"code": "unknown_method", "message": "unknown method"}}),
                ))
            }
            BATCH_OPERATION => {
                let vectors = request["params"]["items"]
                    .as_array()?
                    .iter()
                    .map(|item| json!({"id": item["id"], "content_sha256": item["content_sha256"], "vector": [1.0, 0.0]}))
                    .collect::<Vec<_>>();
                Some(json!({"fingerprint": "pinned", "table_epoch": 1, "vectors": vectors}))
            }
            _ => None,
        }
    }
}

#[derive(Default)]
pub struct Counts {
    #[doc(hidden)]
    pub opens: usize,
    #[doc(hidden)]
    pub closes: usize,
    #[doc(hidden)]
    pub active: usize,
    #[doc(hidden)]
    pub queries: usize,
    pub(crate) connections: usize,
    /// Connections the fake has accepted and not yet seen close.
    pub(crate) live: usize,
}

pub struct Daemon {
    _directory: tempfile::TempDir,
    #[doc(hidden)]
    pub path: PathBuf,
    #[doc(hidden)]
    pub counts: Arc<(Mutex<Counts>, Condvar)>,
    stop: tokio::sync::oneshot::Sender<()>,
    server: std::thread::JoinHandle<()>,
    pub(super) release: tokio::sync::watch::Sender<bool>,
    release_open: tokio::sync::watch::Sender<bool>,
    _disconnect: tokio::sync::watch::Sender<bool>,
    #[cfg_attr(not(test), allow(dead_code))]
    whole_lists_only: Arc<AtomicBool>,
}

impl Daemon {
    pub fn start(query_group: usize, disconnect_first_group: bool) -> Self {
        Self::start_inner(query_group, disconnect_first_group, None, None, None, false)
    }

    pub fn with_held_consent_open(scope: Value) -> Self {
        Self::start_inner(1, false, Some(scope), None, None, false)
    }

    pub fn with_computer(computer: Arc<Mutex<Computer>>) -> Self {
        Self::start_inner(1, false, None, None, Some(computer), false)
    }

    #[cfg(all(test, unix))]
    pub(crate) fn with_local_computer(computer: Computer) -> Self {
        Self::start_inner(
            1,
            false,
            None,
            None,
            Some(Arc::new(Mutex::new(computer))),
            true,
        )
    }

    #[cfg(test)]
    pub(super) fn with_catalog_state(state: Option<&'static str>) -> Self {
        Self::start_inner(1, false, None, state, None, false)
    }

    /// A daemon that ignores the module a `catalog.list` request names.
    #[cfg(test)]
    pub(super) fn with_whole_lists_only() -> Self {
        let daemon = Self::start(1, false);
        daemon.whole_lists_only.store(true, Ordering::SeqCst);
        daemon
    }

    fn start_inner(
        query_group: usize,
        disconnect_first_group: bool,
        held_open_scope: Option<Value>,
        state: Option<&'static str>,
        computer: Option<Arc<Mutex<Computer>>>,
        _use_local_socket: bool,
    ) -> Self {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("connection.json");
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let key = vec![0x42; subc_transport::KEY_LEN];
        let daemon_id = [0x24; subc_transport::DAEMON_ID_LEN];
        #[cfg(unix)]
        let (local_endpoint, local_listener) = if _use_local_socket {
            let path = directory.path().join("test.sock");
            let listener = std::os::unix::net::UnixListener::bind(&path).unwrap();
            listener.set_nonblocking(true).unwrap();
            (
                Some(connection_file::LocalEndpoint::Unix { path }),
                Some(listener),
            )
        } else {
            (None, None)
        };
        #[cfg(not(unix))]
        let local_endpoint = None;
        connection_file::write_atomic_with_local_endpoint(
            &path,
            &ConnectionInfo {
                schema: SCHEMA_VERSION,
                wire_version: Some(subc_protocol::PROTOCOL_VERSION),
                endpoints: vec![Endpoint {
                    host: "127.0.0.1".into(),
                    port: listener.local_addr().unwrap().port(),
                }],
                key: key.clone(),
                daemon_id,
                pid: std::process::id(),
                daemon_ver: FAKE_DAEMON_VERSION.into(),
            },
            local_endpoint.as_ref(),
        )
        .unwrap();
        let counts = Arc::new((Mutex::new(Counts::default()), Condvar::new()));
        let recorded = counts.clone();
        let whole_lists_only = Arc::new(AtomicBool::new(false));
        let served_whole = Arc::clone(&whole_lists_only);
        let (stop, stopped) = tokio::sync::oneshot::channel();
        let (release, released) = tokio::sync::watch::channel(false);
        let (release_open, open_released) = tokio::sync::watch::channel(false);
        let (disconnect, disconnected) = tokio::sync::watch::channel(false);
        let server = std::thread::spawn(move || {
            tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap().block_on(async move {
                let listener = tokio::net::TcpListener::from_std(listener).unwrap();
                #[cfg(unix)]
                let local_listener = local_listener.map(|listener| tokio::net::UnixListener::from_std(listener).unwrap());
                let mut tasks = tokio::task::JoinSet::new();
                tokio::pin!(stopped);
                loop {
                    tokio::select! {
                        _ = &mut stopped => break,
                        mut stream = async {
                            #[cfg(unix)]
                            if let Some(listener) = &local_listener {
                                return Box::new(listener.accept().await.unwrap().0) as Box<dyn TestSocket>;
                            }
                            Box::new(listener.accept().await.unwrap().0) as Box<dyn TestSocket>
                        } => {
                            let key = key.clone();
                            let counts = recorded.clone();
                            let mut released = released.clone();
                            let mut open_released = open_released.clone();
                            let mut disconnected = disconnected.clone();
                            let held_open_scope = held_open_scope.clone();
                            let computer = computer.clone();
                            let served_whole = served_whole.clone();
                            tasks.spawn(async move {
                                subc_transport::authenticate_server(&mut stream, &key, &daemon_id, FAKE_DAEMON_VERSION, Duration::from_secs(30)).await.unwrap();
                                let connection = {
                                    let mut count = counts.0.lock().unwrap_or_else(PoisonError::into_inner);
                                    count.connections += 1;
                                    count.live += 1;
                                    count.connections
                                };
                                let mut active = 0;
                                let mut pending = Vec::new();
                                let mut held = Vec::new();
                                let mut held_opens = Vec::new();
                                let mut generation = 0;
                                loop {
                                    let request = tokio::select! {
                                        Ok(()) = disconnected.changed(), if connection == 1 => break,
                                        request = aft_base::subc_fake::read_frame(&mut stream) => match request {
                                            Ok(Some(request)) => request,
                                            _ => break,
                                        },
                                        Ok(()) = released.changed() => {
                                            for (request, value) in held.drain(..) {
                                                respond(&mut stream, &request, value, false).await;
                                            }
                                            continue;
                                        },
                                        Ok(()) = open_released.changed() => {
                                            for (request, value) in held_opens.drain(..) {
                                                respond(&mut stream, &request, value, false).await;
                                            }
                                            continue;
                                        }
                                    };
                                    // Slow-query tests withhold application replies, not transport
                                    // liveness. Ignoring probes makes the SDK retire a healthy route.
                                    if request.header.ty == FrameType::Ping {
                                        let pong = Frame::build(FrameType::Pong, Flags::new(false, Priority::Interactive, false), 0, 0, request.header.corr, Vec::new()).unwrap();
                                        subc_transport::write_frame(&mut stream, &pong).await.unwrap();
                                        continue;
                                    }
                                    if request.header.ty == FrameType::Goodbye {
                                        active -= 1;
                                        let mut count = counts.0.lock().unwrap_or_else(PoisonError::into_inner);
                                        count.active -= 1;
                                        count.closes += 1;
                                        counts.1.notify_all();
                                        continue;
                                    }
                                    if request.header.ty != FrameType::Request { continue; }
                                    let value: Value = serde_json::from_slice(&request.body).unwrap();
                                    let computer = computer
                                        .as_ref()
                                        .map(|computer| computer.lock().unwrap_or_else(PoisonError::into_inner).clone());
                                    if let Some(reply) = computer.as_ref().and_then(|computer| computer.replies.as_ref()).and_then(|reply| reply(&value)) {
                                        match reply {
                                            Reply::Response(body) => respond(&mut stream, &request, body, false).await,
                                            #[cfg(test)]
                                            Reply::RecordedResponse(body) => respond_bytes(&mut stream, &request, body, false).await,
                                            #[cfg(all(test, unix))]
                                            Reply::Withhold => {},
                                            Reply::Error(body) => respond(&mut stream, &request, body, true).await,
                                            Reply::EngineDisconnected => {
                                                let push = Frame::build_with_version(request.header.ver, FrameType::Push, Flags(0), 0, 0, 0,
                                                    serde_json::to_vec(&json!({"op":"route.closed", "module_id":"synapse", "reason":"restart", "channels":[request.header.channel]})).unwrap()).unwrap();
                                                subc_transport::write_frame(&mut stream, &push).await.unwrap();
                                                let goodbye = Frame::build_with_version(request.header.ver, FrameType::Goodbye, Flags(0), request.header.channel, request.header.epoch, 0, Vec::new()).unwrap();
                                                subc_transport::write_frame(&mut stream, &goodbye).await.unwrap();
                                            }
                                        }
                                        continue;
                                    }
                                    if let Some(reply) = computer.as_ref().and_then(|computer| computer.reply(&value)) {
                                        respond(&mut stream, &request, reply, false).await;
                                        continue;
                                    }
                                    let reply = match value["op"].as_str() {
                                        Some("catalog.list") => {
                                            let version = computer.as_ref().map_or("1", |computer| computer.module_version);
                                            let mut module = json!({"module_id":"synapse","module_version":version,"roles":[{"role":"management_surface",
                                                "operations":[{"name":"models.list","kind":"query"},{"name":"embed.query","kind":"query"},{"name":"embed.batch","kind":"query"},{"name":"rerank.score","kind":"query"}],
                                                "config_schema":{"type":"object"},"observability":[],"identity_scope":[]}],"control_ops":[]});
                                            if let Some(state) = state {
                                                module["state"] = json!(state);
                                            }
                                            let listed = computer.as_ref().is_none_or(|computer| computer.listed);
                                            // This module offers the same operations and must
                                            // not be taken for Synapse.
                                            let mut other = module.clone();
                                            other["module_id"] = json!("other");
                                            let modules = if listed { json!([other, module]) } else { json!([other]) };
                                            // The whole list is large, and every workspace asks.
                                            assert_eq!(value["module_id"], SYNAPSE_MODULE_ID, "AFT asked for every module");
                                            if served_whole.load(Ordering::SeqCst) {
                                                aft_base::subc_fake::old_catalog_reply(1, &modules)
                                            } else {
                                                aft_base::subc_fake::catalog_reply(&value, 1, &modules)
                                            }
                                        },
                                        Some("route.open") => {
                                            {
                                                let mut count = counts.0.lock().unwrap_or_else(PoisonError::into_inner);
                                                count.opens += 1;
                                                generation = count.opens;
                                                count.active += 1;
                                            }
                                            active += 1;
                                            counts.1.notify_all();
                                            let reply = json!({"op":"route.open","route_channel":6 + generation,"route_epoch":1});
                                            if held_open_scope.as_ref() == Some(&value["scope"]) && !*open_released.borrow() {
                                                held_opens.push((request, reply));
                                                continue;
                                            }
                                            reply
                                        },
                                        _ if value["method"] == MODELS_LIST_OPERATION => json!({"models":[{"model":pause_test_support::MODEL,"fingerprint":"pinned","table_epoch":1,"dims":2,"recommended_batch":{"rows":100,"token_budget":8192}}]}),
                                        _ if value["method"] == QUERY_OPERATION || value["method"] == "rerank.score" => {
                                            counts.0.lock().unwrap_or_else(PoisonError::into_inner).queries += 1;
                                            counts.1.notify_all();
                                            match value["params"]["text"].as_str() {
                                                Some("timeout") => continue,
                                                Some("held") if !*released.borrow() => {
                                                    held.push((request, query_reply(&value)));
                                                    continue;
                                                },
                                                Some("module-error") => {
                                                    respond(&mut stream, &request, json!({"code":"test_refused","message":"request rejected"}), true).await;
                                                    continue;
                                                },
                                                Some("malformed") => {
                                                    let frame = Frame::build(FrameType::Response, Flags::new(false, Priority::Interactive, false), request.header.channel, request.header.epoch, request.header.corr, b"{".to_vec()).unwrap();
                                                    subc_transport::write_frame(&mut stream, &frame).await.unwrap();
                                                    continue;
                                                },
                                                Some("lane-paused") => {
                                                    respond(&mut stream, &request, pause_test_support::pause_reply(json!(1_000)), false).await;
                                                    continue;
                                                },
                                                Some("application-error") => {
                                                    respond(&mut stream, &request, json!({"error":{"code":"test_rejected","message":"application rejected"}}), false).await;
                                                    continue;
                                                },
                                                _ => {}
                                            }
                                            pending.push((request, value));
                                            if pending.len() < query_group { continue; }
                                            // The real consumer enforces its 1024-request route window.
                                            // Holding these replies proves requests overlap on the wire.
                                            if disconnect_first_group && generation == 1 {
                                                // Keep every caller pending until the test drops the socket.
                                                continue;
                                            }
                                            for (request, value) in pending.drain(..) {
                                                respond(&mut stream, &request, query_reply(&value), false).await;
                                            }
                                            continue;
                                        },
                                        _ if value["method"] == "consent.test_timeout" => {
                                            counts.0.lock().unwrap_or_else(PoisonError::into_inner).queries += 1;
                                            counts.1.notify_all();
                                            continue;
                                        },
                                        _ if value["method"] == "consent.test_held" => {
                                            counts.0.lock().unwrap_or_else(PoisonError::into_inner).queries += 1;
                                            counts.1.notify_all();
                                            if !*released.borrow() {
                                                held.push((request, json!({"result":{"ok":true}})));
                                                continue;
                                            }
                                            json!({"result":{"ok":true}})
                                        },
                                        _ if value["method"] == "consent.test_error" => {
                                            respond(&mut stream, &request, json!({"code":"test_refused","message":"refused"}), true).await;
                                            continue;
                                        },
                                        _ => json!({"result":{"ok":true}}),
                                    };
                                    respond(&mut stream, &request, reply, false).await;
                                }
                                {
                                    let mut count = counts.0.lock().unwrap_or_else(PoisonError::into_inner);
                                    count.active -= active;
                                    count.live -= 1;
                                }
                                counts.1.notify_all();
                            });
                        }
                    }
                }
                tasks.abort_all();
            });
        });
        Self {
            _directory: directory,
            path,
            counts,
            stop,
            server,
            release,
            release_open,
            _disconnect: disconnect,
            whole_lists_only,
        }
    }

    pub fn release_consent_open(&self) {
        self.release_open.send(true).unwrap();
    }

    pub fn release_replies(&self) {
        self.release.send(true).unwrap();
    }

    #[cfg(test)]
    pub(super) fn disconnect_first_connection(&self) {
        self._disconnect.send(true).unwrap();
    }

    #[cfg(test)]
    pub(crate) fn config(&self, root: usize) -> SemanticBackendConfig {
        SemanticBackendConfig {
            backend: crate::config::SemanticBackend::Synapse,
            model: pause_test_support::MODEL.into(),
            subc_connection_file: Some(self.path.clone()),
            route_project_root: Some(self._directory.path().join(format!("root-{root}"))),
            timeout_ms: 5_000,
            query_instruction: "off".into(),
            ..Default::default()
        }
    }

    pub fn wait_closed(&self) {
        let (count, _) = self
            .counts
            .1
            .wait_timeout_while(
                self.counts.0.lock().unwrap_or_else(PoisonError::into_inner),
                Duration::from_secs(30),
                |count| count.active != 0,
            )
            .unwrap_or_else(PoisonError::into_inner);
        let active = count.active;
        drop(count);
        assert_eq!(active, 0, "completed clients left routes open");
    }

    /// Wait until the fake holds exactly `live` open connections.
    #[cfg(test)]
    pub(super) fn wait_live(&self, live: usize) {
        let (count, _) = self
            .counts
            .1
            .wait_timeout_while(
                self.counts.0.lock().unwrap_or_else(PoisonError::into_inner),
                Duration::from_secs(5),
                |count| count.live != live,
            )
            .unwrap_or_else(PoisonError::into_inner);
        let actual = count.live;
        drop(count);
        assert_eq!(actual, live, "unexpected open daemon connections");
    }

    #[cfg(test)]
    pub(super) fn wait_queries(&self, queries: usize) {
        self.wait_queries_with_timeout(queries, Duration::from_secs(30));
    }

    #[cfg(test)]
    pub(super) fn wait_queries_with_timeout(&self, queries: usize, timeout: Duration) {
        let (counts, _) = self
            .counts
            .1
            .wait_timeout_while(
                self.counts.0.lock().unwrap_or_else(PoisonError::into_inner),
                timeout,
                |counts| counts.queries < queries,
            )
            .unwrap_or_else(PoisonError::into_inner);
        let actual = counts.queries;
        drop(counts);
        assert!(
            actual >= queries,
            "expected {queries} requests on the wire, received {actual}"
        );
    }

    pub fn finish(self) {
        let _ = self.stop.send(());
        self.server.join().unwrap();
    }
}

fn query_reply(value: &Value) -> Value {
    json!({"fingerprint":"pinned","table_epoch":1,"vectors":[{"id":value["params"]["id"],"content_sha256":value["params"]["content_sha256"],"vector":[1.0,0.0]}]})
}

trait TestSocket: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send {}
impl<T: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send> TestSocket for T {}

async fn respond(stream: &mut Box<dyn TestSocket>, request: &Frame, value: Value, error: bool) {
    respond_bytes(stream, request, serde_json::to_vec(&value).unwrap(), error).await;
}

async fn respond_bytes(
    stream: &mut Box<dyn TestSocket>,
    request: &Frame,
    body: Vec<u8>,
    error: bool,
) {
    let frame = Frame::build_with_version(
        request.header.ver,
        if error {
            FrameType::Error
        } else {
            FrameType::Response
        },
        Flags::new(false, Priority::Interactive, false),
        request.header.channel,
        request.header.epoch,
        request.header.corr,
        body,
    )
    .unwrap();
    let _ = subc_transport::write_frame(stream, &frame).await;
}
