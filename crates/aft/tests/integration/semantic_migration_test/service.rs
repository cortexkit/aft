use std::io::Write;
use std::net::{TcpListener, TcpStream};
use std::process::Child;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Instant;

use aft_base::process_spawn::CommandExt as _;
use subc_protocol::session::ModuleControlRequest;
use subc_protocol::{Frame, FrameType};
use subc_transport::authenticate_server;
use tokio::net::TcpStream as Bus;

use super::*;
use crate::standalone_search_deferred_test::read_http_request;
use crate::subc_detach_test::{
    control_flags, read_any_frame_timeout, send_connection_goodbye, send_frame,
    send_head_route_bind, send_tool_call, write_raw_connection_file_with_version,
};

const QUERY: &str = "where do credentials get renewed before they expire";
const FINGERPRINT_PROBE: &str = "semantic index fingerprint probe";
const EXAMPLE_KEY_ENV: &str = "AFT_MIGRATION_TEST_EMBEDDING_KEY";
const DAEMON_VERSION: &str = "0.39.0";

struct Module {
    child: Child,
    stream: Bus,
    corr: u64,
    consumers: tokio::task::JoinHandle<()>,
}

impl Drop for Module {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        self.consumers.abort();
    }
}

impl Module {
    async fn start(fixture: &Fixture, custom_settings: bool, synapse: Option<Value>) -> Self {
        let state = fixture.home.path();
        let listener = write_raw_connection_file_with_version(state, DAEMON_VERSION).await;
        let connection = state.join("subc-connection.json");
        let mut command = Command::new(crate::test_helpers::aft_binary::aft_binary());
        command
            .arg("--subc")
            .arg(&connection)
            .env("HOME", state)
            .env("USERPROFILE", state)
            .env("XDG_DATA_HOME", fixture.data_home())
            .env("XDG_CONFIG_HOME", fixture.config_home())
            .env("XDG_RUNTIME_DIR", state)
            .env("XDG_CACHE_HOME", state.join("cache"))
            .env("FASTEMBED_CACHE_DIR", state.join("fastembed"))
            .env("NO_PROXY", "127.0.0.1")
            .env("AFT_SEMANTIC_QUIET_WINDOW_MS", "50")
            .env("AFT_TEST_DISABLE_FILE_WATCHER", "1")
            .env("AFT_TEST_DISABLE_LSP_AUTO_INSTALL", "1")
            .env_remove("AFT_STORAGE_DIR")
            .env_remove("AFT_CACHE_DIR")
            .env_remove("AFT_DATA_HOME")
            .env_remove("SUBC_MODULE_ID")
            .env_remove("SUBC_LAUNCH_NONCE")
            .env_remove("SUBC_LAUNCH_NONCE_FD")
            .env_remove(EXAMPLE_KEY_ENV)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(fs::File::create(state.join("module.stderr")).unwrap());
        crate::test_helpers::assert_child_storage_isolated(&command);
        #[cfg(target_os = "linux")]
        crate::test_helpers::subc_pin::prepare_within(&command, state).unwrap();
        let child = command.spawn_locked().unwrap();
        let mut child = KillOnFailure(Some(child));
        let (mut stream, _) = tokio::time::timeout(DEADLINE, listener.accept())
            .await
            .unwrap_or_else(|_| {
                panic!(
                    "module did not connect: {}",
                    fs::read_to_string(state.join("module.stderr")).unwrap()
                )
            })
            .unwrap();
        authenticate_server(
            &mut stream,
            &[0x42; subc_transport::KEY_LEN],
            &[0x24; subc_transport::DAEMON_ID_LEN],
            DAEMON_VERSION,
            DEADLINE,
        )
        .await
        .unwrap();
        let hello = read_any_frame_timeout(&mut stream, "module hello").await;
        assert_eq!(hello.header.ty, FrameType::Hello);
        send_frame(
            &mut stream,
            Frame::build(
                FrameType::HelloAck,
                control_flags(),
                0,
                0,
                hello.header.corr,
                serde_json::to_vec(&aft_subc::testing::supported_service_ack()).unwrap(),
            )
            .unwrap(),
        )
        .await;
        let consumers = tokio::spawn(async move {
            let mut active = tokio::task::JoinSet::new();
            loop {
                tokio::select! {
                    accepted = listener.accept() => {
                        let (mut client, _) = accepted.unwrap();
                        let synapse = synapse.clone();
                        active.spawn(async move {
                            if authenticate_server(&mut client, &[0x42; subc_transport::KEY_LEN],
                                &[0x24; subc_transport::DAEMON_ID_LEN], DAEMON_VERSION, DEADLINE).await.is_err() {
                                return;
                            }
                            let Ok(Some(first)) = crate::subc_fake::read_frame(&mut client).await else { return };
                            if let Some(models) = synapse {
                                serve_synapse(client, first, models).await;
                            } else {
                                crate::subc_fake::serve_without_modules(client, first).await;
                            }
                        });
                    }
                    done = active.join_next(), if !active.is_empty() => { done.unwrap().unwrap(); }
                }
            }
        });
        if !custom_settings {
            crate::test_helpers::service_peer::finish_startup(&mut stream, &hello, &[]).await;
        }
        Self {
            child: child.0.take().unwrap(),
            stream,
            corr: 100,
            consumers,
        }
    }

    async fn bind(&mut self, fixture: &Fixture) {
        send_head_route_bind(&mut self.stream, &fixture.root).await;
    }

    async fn reply(&mut self, corr: u64) -> (FrameType, Value) {
        tokio::time::timeout(DEADLINE, async {
            loop {
                let frame = read_any_frame_timeout(&mut self.stream, "module reply").await;
                if frame.header.corr == corr
                    && matches!(frame.header.ty, FrameType::Response | FrameType::Error)
                {
                    return (
                        frame.header.ty,
                        serde_json::from_slice(&frame.body).unwrap(),
                    );
                }
            }
        })
        .await
        .expect("module reply deadline")
    }

    async fn tool(&mut self, name: &str, arguments: Value) -> Value {
        self.corr += 1;
        send_tool_call(&mut self.stream, 1, self.corr, name, arguments).await;
        let (kind, reply) = self.reply(self.corr).await;
        assert_eq!(kind, FrameType::Response, "{name}: {reply:#}");
        reply
    }

    async fn health(&mut self) -> Value {
        self.corr += 1;
        send_frame(
            &mut self.stream,
            Frame::build(
                FrameType::Request,
                control_flags(),
                0,
                0,
                self.corr,
                serde_json::to_vec(&ModuleControlRequest::HealthCheck {}).unwrap(),
            )
            .unwrap(),
        )
        .await;
        let (kind, reply) = self.reply(self.corr).await;
        assert_eq!(kind, FrameType::Response, "{reply:#}");
        reply
    }

    async fn finish(&mut self) {
        send_connection_goodbye(&mut self.stream).await;
        let status = tokio::time::timeout(DEADLINE, async {
            loop {
                if let Some(status) = self.child.try_wait().unwrap() {
                    break status;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("module did not exit after Goodbye");
        assert!(status.success(), "{status}");
    }
}

struct KillOnFailure(Option<Child>);

impl Drop for KillOnFailure {
    fn drop(&mut self) {
        if let Some(child) = &mut self.0 {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

#[derive(Debug)]
struct EmbeddingRequest {
    inputs: Vec<String>,
    authorization: Option<String>,
}

#[derive(Debug, Default)]
struct Counts {
    documents: usize,
    probes: usize,
    queries: usize,
}

pub(crate) struct Embedder {
    url: String,
    requests: Arc<Mutex<Vec<EmbeddingRequest>>>,
    address: std::net::SocketAddr,
    stopping: Arc<AtomicBool>,
    server: Option<thread::JoinHandle<()>>,
}

impl Embedder {
    pub(crate) fn start(backend: &'static str, requires_key: bool) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let requests = Arc::new(Mutex::new(Vec::new()));
        let recorded = Arc::clone(&requests);
        let stopping = Arc::new(AtomicBool::new(false));
        let stopped = Arc::clone(&stopping);
        let server = thread::spawn(move || {
            for mut stream in listener.incoming().map(Result::unwrap) {
                if stopped.load(Ordering::Acquire) {
                    break;
                }
                let Some(request) = read_http_request(&mut stream) else {
                    // AFT also checks whether the endpoint accepts TCP connections.
                    continue;
                };
                let (head, body) = request.split_once("\r\n\r\n").unwrap();
                let value: Value = serde_json::from_str(body).unwrap();
                let route = if backend == "ollama" {
                    "/api/embed"
                } else {
                    "/v1/embeddings"
                };
                assert!(head.starts_with(&format!("POST {route} ")), "{head}");
                assert_eq!(value["model"], "fixture-embedding");
                let inputs = match &value["input"] {
                    Value::String(input) => vec![input.clone()],
                    input => serde_json::from_value::<Vec<String>>(input.clone()).unwrap(),
                };
                let authorization = head.lines().find_map(|line| {
                    let (name, value) = line.split_once(':')?;
                    name.eq_ignore_ascii_case("authorization")
                        .then(|| value.trim().to_owned())
                });
                let accepted =
                    !requires_key || authorization.as_deref() == Some("Bearer example-fixture-key");
                let count = inputs.len();
                recorded.lock().unwrap().push(EmbeddingRequest {
                    inputs,
                    authorization,
                });
                let (status, body) = if !accepted {
                    (
                        "401 Unauthorized",
                        json!({"error":"fixture requires a bearer key"}),
                    )
                } else if backend == "ollama" {
                    ("200 OK", json!({"embeddings":vec![[1.0, 0.0, 0.0]; count]}))
                } else {
                    let vectors: Vec<_> = (0..count)
                        .map(|index| json!({"index":index,"embedding":[1.0,0.0,0.0]}))
                        .collect();
                    ("200 OK", json!({"data":vectors}))
                };
                let body = body.to_string();
                write!(stream, "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).unwrap();
            }
        });
        Self {
            url: format!("http://{address}"),
            requests,
            address,
            stopping,
            server: Some(server),
        }
    }

    fn counts(&self) -> Counts {
        self.requests
            .lock()
            .unwrap()
            .iter()
            .flat_map(|request| &request.inputs)
            .fold(Counts::default(), |mut counts, input| {
                if input.contains(QUERY) {
                    counts.queries += 1;
                } else if input == FINGERPRINT_PROBE {
                    counts.probes += 1;
                } else {
                    counts.documents += 1;
                }
                counts
            })
    }

    pub(crate) fn settings(&self, backend: &str) -> Value {
        json!({
            "indexes": {"semantic": true, "trigram": true, "callgraph": false},
            "semantic": {"backend":backend, "model":"fixture-embedding", "base_url":self.url},
        })
    }
}

impl Drop for Embedder {
    fn drop(&mut self) {
        self.stopping.store(true, Ordering::Release);
        drop(TcpStream::connect(self.address));
        if let Err(panic) = self.server.take().unwrap().join() {
            if !thread::panicking() {
                std::panic::resume_unwind(panic);
            }
        }
    }
}

fn wait_standalone_ready(aft: &mut AftProcess) {
    let deadline = Instant::now() + DEADLINE;
    loop {
        let status = standalone_call(aft, "status", json!({}));
        if status["semantic_index"]["status"] == "ready" {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "semantic index did not build: {status:#}"
        );
        thread::sleep(Duration::from_millis(20));
    }
}

async fn wait_module_semantic(module: &mut Module, expected: &str) -> Value {
    let deadline = Instant::now() + DEADLINE;
    loop {
        let status = module.tool("status", json!({})).await;
        let index = &status["structuredContent"]["semantic_index"];
        if index["status"] == expected && index["filling"] != true {
            return index.clone();
        }
        assert!(
            Instant::now() < deadline,
            "semantic index did not reach {expected}: {index:#}"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

async fn remote_index_survives_migration(backend: &'static str) {
    let fixture = Fixture::new();
    let embedder = Embedder::start(backend, false);
    fixture.write_user_file(&embedder.settings(backend));

    let mut standalone = fixture.standalone(&[]);
    let configured = fixture.configure(&mut standalone);
    assert_eq!(configured["success"], true, "{configured:#}");
    wait_standalone_ready(&mut standalone);
    assert!(standalone.shutdown().success());
    let built = embedder.counts();
    assert!(built.documents > 0, "{built:?}");
    assert_eq!(built.queries, 0);
    let storage = fixture.data_home().join("cortexkit/aft");
    assert!(aft_index::data_layer::runtime::has_family_store(
        &fixture.root,
        &storage
    ));

    let mut module = Module::start(&fixture, false, None).await;
    module.bind(&fixture).await;
    wait_module_semantic(&mut module, "ready").await;
    let bound = embedder.counts();
    assert_eq!(
        bound.documents, built.documents,
        "first service bind re-embedded unchanged files: built {built:?}; bound {bound:?}"
    );
    assert_eq!(bound.queries, 0);
    // The fingerprint probe learns the dimension, but is not a document.
    assert_eq!(
        bound.probes,
        built.probes + 1,
        "built {built:?}; bound {bound:?}"
    );
    let search = module.tool("search", json!({"query":QUERY})).await;
    assert_ne!(search["isError"], true, "{search:#}");
    assert_eq!(
        search["structuredContent"]["semantic_status"], "ready",
        "{search:#}"
    );
    assert!(search.to_string().contains("token.rs"), "{search:#}");
    module.finish().await;
    let searched = embedder.counts();
    assert_eq!(searched.documents, built.documents, "{searched:?}");
    assert_eq!(searched.queries, 1, "{searched:?}");
}

#[tokio::test]
async fn openai_compatible_index_survives_standalone_to_service() {
    remote_index_survives_migration("openai_compatible").await;
}

#[tokio::test]
async fn ollama_index_survives_standalone_to_service() {
    remote_index_survives_migration("ollama").await;
}

fn agent_text(reply: &Value) -> String {
    reply["content"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|item| item["text"].as_str())
        .collect::<Vec<_>>()
        .join("\n")
}

async fn respond(stream: &mut Bus, request: &Frame, kind: FrameType, body: Value) {
    send_frame(
        stream,
        Frame::build_with_version(
            request.header.ver,
            kind,
            request.header.flags,
            request.header.channel,
            request.header.epoch,
            request.header.corr,
            serde_json::to_vec(&body).unwrap(),
        )
        .unwrap(),
    )
    .await;
}

// Let AFT negotiate its real config gate. The fixture supplies the service's
// refusal and approval state, never the filtered settings used by the module.
async fn refuse_user_settings(module: &mut Module, fixture: &Fixture, stamped: bool) -> Value {
    let mut declared = false;
    let mut refused = false;
    let mut approval_answered = false;
    let mut service =
        aft_subc::testing::ServiceResponder::default().with_settings_approval(stamped);
    tokio::time::timeout(DEADLINE, async {
        loop {
            let request = read_any_frame_timeout(&mut module.stream, "settings startup").await;
            if let Some(reply) = service.response(&request, &[
                "config.declare", "config.get", "config.modules", "catalog.update",
            ]) {
                send_frame(&mut module.stream, reply).await;
                continue;
            }
            assert_eq!(request.header.ty, FrameType::Request);
            let body: Value = serde_json::from_slice(&request.body).unwrap();
            let op = body["op"].as_str().unwrap();
            let (kind, reply) = match op {
                "config.declare" => {
                    assert_eq!(body["user_file"], json!(fixture.user_file()));
                    declared = true;
                    (FrameType::Response, json!({"op":op}))
                }
                "config.get" => {
                    assert!(declared);
                    refused = true;
                    (FrameType::Error, json!({"code":"value_invalid","message":"semantic.api_key requires a vault reference"}))
                }
                "config.modules" => {
                    assert!(refused);
                    approval_answered = true;
                    (FrameType::Response, json!({"op":op,"stamped":stamped,"modules":[]}))
                }
                "catalog.update" => (FrameType::Response, json!({"op":op})),
                _ => panic!("unexpected settings request: {body:#}"),
            };
            respond(&mut module.stream, &request, kind, reply).await;
            if op == "catalog.update" && body["ready"] == true { break; }
        }
        assert!(approval_answered);
        crate::test_helpers::service_peer::register(&module.stream, service, &[]);
        loop {
            let health = module.health().await;
            if health["metrics"].get("root_count").is_some() {
                return health;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }).await.expect("settings gate did not open")
}

#[tokio::test]
async fn env_key_is_omitted_when_service_settings_approval_is_off() {
    let fixture = Fixture::new();
    let embedder = Embedder::start("openai_compatible", true);
    let mut settings = embedder.settings("openai_compatible");
    settings["semantic"]["api_key"] = json!(format!("{{env:{EXAMPLE_KEY_ENV}}}"));
    fixture.write_user_file(&settings);
    let saved = fs::read(fixture.user_file()).unwrap();

    // The same file succeeds in standalone with a key from the shell.
    let mut standalone =
        fixture.standalone(&[(EXAMPLE_KEY_ENV, OsStr::new("example-fixture-key"))]);
    let configured = fixture.configure(&mut standalone);
    assert_eq!(configured["success"], true, "{configured:#}");
    wait_standalone_ready(&mut standalone);
    assert!(standalone.shutdown().success());
    let before = embedder.requests.lock().unwrap().len();
    assert!(before > 0);
    assert!(embedder
        .requests
        .lock()
        .unwrap()
        .iter()
        .all(|request| request.authorization.as_deref() == Some("Bearer example-fixture-key")));

    let mut module = Module::start(&fixture, true, None).await;
    let health = refuse_user_settings(&mut module, &fixture, false).await;
    assert!(
        health.to_string().contains("semantic.api_key"),
        "{health:#}"
    );
    assert!(health.to_string().contains("vault"), "{health:#}");
    assert_eq!(fs::read(fixture.user_file()).unwrap(), saved);
    module.bind(&fixture).await;
    let read = module.tool("read", json!({"path":"token.rs"})).await;
    assert_ne!(read["isError"], true, "{read:#}");
    assert!(agent_text(&read).contains(SOURCE.trim()), "{read:#}");

    let failed = wait_module_semantic(&mut module, "failed").await;
    assert!(failed.to_string().contains("401"), "{failed:#}");
    let search = module
        .tool("search", json!({"query":"rotate_access_token"}))
        .await;
    let text = agent_text(&search);
    assert_eq!(search["isError"], false, "{search:#}");
    assert_eq!(
        search["structuredContent"]["semantic_status"], "unavailable",
        "{search:#}"
    );
    assert!(text.contains("token.rs"), "{search:#}");
    assert!(
        text.contains("lexical fallback") && text.contains("401"),
        "{text}"
    );
    {
        let requests = embedder.requests.lock().unwrap();
        assert!(requests.len() > before, "no service requests: {requests:?}");
        assert!(
            requests[before..]
                .iter()
                .all(|request| request.authorization.is_none()),
            "{requests:?}"
        );
    }
    wait_for_root_health_reason(&mut module, "401").await;
    module.finish().await;
}

#[tokio::test]
async fn refused_env_key_uses_standard_settings_when_approval_is_on() {
    let fixture = Fixture::new();
    // The valid setting is deliberately different from the standard setting,
    // so a successful read alone cannot be mistaken for accepting the file.
    fixture.write_user_file(&json!({"indexes":{"trigram":false,"semantic":false},
        "semantic":{"api_key":format!("{{env:{EXAMPLE_KEY_ENV}}}")}}));
    let mut module = Module::start(&fixture, true, None).await;
    let health = refuse_user_settings(&mut module, &fixture, true).await;
    assert!(
        health.to_string().contains("standard settings"),
        "{health:#}"
    );
    module.bind(&fixture).await;
    // A database that is busy at the bind keeps every index off until AFT
    // retries. With the refused file in use they would stay off for good.
    let deadline = tokio::time::Instant::now() + DEADLINE;
    loop {
        let status = module.tool("status", json!({})).await;
        if status["structuredContent"]["features"]["semantic_search"] == true {
            break;
        }
        assert!(tokio::time::Instant::now() < deadline, "{status:#}");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let read = module.tool("read", json!({"path":"token.rs"})).await;
    assert_ne!(read["isError"], true, "{read:#}");
    assert!(agent_text(&read).contains(SOURCE.trim()), "{read:#}");
    module.finish().await;
}

async fn serve_synapse(mut stream: Bus, first: Frame, models: Value) {
    if first.header.ty == FrameType::Goodbye {
        return;
    }
    let asked: Value = serde_json::from_slice(&first.body).unwrap();
    if asked["module_id"] != "synapse" {
        crate::subc_fake::serve_without_modules(stream, first).await;
        return;
    }
    let catalog = crate::subc_fake::catalog_reply(
        &asked,
        1,
        &json!([{
            "module_id":"synapse", "module_version":"1", "roles":[{"role":"management_surface",
                "operations":[{"name":"models.list","kind":"query"},{"name":"embed.query","kind":"query"},
                    {"name":"embed.batch","kind":"query"}],
                "config_schema":{"type":"object"},"observability":[],"identity_scope":[]}],"control_ops":[]
        }]),
    );
    respond(&mut stream, &first, FrameType::Response, catalog).await;
    // Reranker discovery also lists Synapse, but will not open a route when
    // the catalog advertises only embedding operations.
    let Ok(Some(route)) = crate::subc_fake::read_frame(&mut stream).await else {
        return;
    };
    if route.header.ty == FrameType::Goodbye {
        return;
    }
    let body: Value = serde_json::from_slice(&route.body).unwrap();
    assert_eq!(body["op"], "route.open");
    respond(
        &mut stream,
        &route,
        FrameType::Response,
        json!({"op":"route.open","route_channel":7,"route_epoch":1}),
    )
    .await;
    while let Ok(Some(request)) = crate::subc_fake::read_frame(&mut stream).await {
        if request.header.ty == FrameType::Goodbye {
            break;
        }
        let body: Value = serde_json::from_slice(&request.body).unwrap();
        assert_eq!(
            body["method"], "models.list",
            "an unserved model must not embed: {body:#}"
        );
        respond(&mut stream, &request, FrameType::Response, models.clone()).await;
    }
}

#[tokio::test]
async fn lone_local_model_name_is_requested_from_the_service_catalog() {
    let fixture = Fixture::new();
    fixture.write_user_file(&json!({"semantic":{"model":"all-MiniLM-L6-v2"}}));
    let catalog: Value = serde_json::from_str(include_str!(
        "../../../../aft-index/tests/fixtures/synapse/models-list-default-v1/one-pair-installed.json"
    )).unwrap();
    let mut module = Module::start(&fixture, false, Some(catalog["response"].clone())).await;
    module.bind(&fixture).await;

    let deadline = Instant::now() + DEADLINE;
    loop {
        let search = module
            .tool("search", json!({"query":"rotate_access_token"}))
            .await;
        let text = agent_text(&search);
        if text.contains("all-MiniLM-L6-v2") {
            assert_ne!(search["isError"], true, "{search:#}");
            assert_eq!(
                search["structuredContent"]["semantic_status"], "unavailable",
                "{search:#}"
            );
            assert!(text.contains("gte-modernbert-base-metal"), "{search:#}");
            assert!(text.contains("token.rs"), "{search:#}");
            break;
        }
        assert!(
            Instant::now() < deadline,
            "no model-specific disclosure: {search:#}"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    wait_for_root_health_reason(&mut module, "synapse_model_unavailable").await;
    module.finish().await;
}

async fn wait_for_root_health_reason(module: &mut Module, cause: &str) {
    let deadline = Instant::now() + DEADLINE;
    loop {
        let health = module.health().await;
        let component = &health["metrics"]["roots"][0]["semantic_index"];
        if component["status"] == "degraded"
            && component["reason"]
                .as_str()
                .is_some_and(|reason| reason.contains(cause))
        {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "health did not disclose {cause}: {component:#}"
        );
        tokio::time::sleep(Duration::from_millis(40)).await;
    }
}
