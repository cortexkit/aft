use super::*;
use cortexkit_role_tool_display::{validate_write, DisplayLimits, DisplayWrite};
use subc_client_rs::{ConsumerOptions, SubcConsumer};
use subc_protocol::{Frame, FrameType};
use subc_transport::connection_file::{self, ConnectionInfo, Endpoint};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Notify;

const VERSION: &str = "0.39.0";
const KEY: [u8; subc_transport::KEY_LEN] = [0x42; subc_transport::KEY_LEN];
const DAEMON_ID: [u8; subc_transport::DAEMON_ID_LEN] = [0x24; subc_transport::DAEMON_ID_LEN];

#[derive(Default)]
struct Daemon {
    state: parking_lot::Mutex<State>,
    disconnect: Notify,
    disconnected: Notify,
}

#[derive(Default)]
struct State {
    modules: Vec<Value>,
    generation: u64,
    /// The module that each `catalog.list` request named.
    lists: Vec<Option<String>>,
    /// Answer with every module, whichever one a request names.
    old_daemon: bool,
    opens: Vec<String>,
    describes: usize,
    writes: Vec<(u16, String)>,
    close_on_write: bool,
}

impl Daemon {
    async fn serve(self: Arc<Self>, listener: TcpListener) {
        loop {
            let (mut stream, _) = listener.accept().await.unwrap();
            subc_transport::authenticate_server(
                &mut stream,
                &KEY,
                &DAEMON_ID,
                VERSION,
                Duration::from_secs(30),
            )
            .await
            .unwrap();
            tokio::select! {
                () = self.connection(&mut stream) => {},
                () = self.disconnect.notified() => {
                    drop(stream);
                    self.disconnected.notify_one();
                }
            }
        }
    }

    async fn connection(&self, stream: &mut TcpStream) {
        while let Some(frame) = subc_transport::read_frame(stream).await.unwrap() {
            match frame.header.ty {
                FrameType::Goodbye if frame.header.channel == 0 => return,
                FrameType::Goodbye => continue,
                FrameType::Ping => reply(stream, &frame, FrameType::Pong, vec![]).await,
                FrameType::Request => {
                    if let Some(response) = crate::subc::subc_fake::server_describe_reply(&frame) {
                        subc_transport::write_frame(stream, &response)
                            .await
                            .unwrap();
                        continue;
                    }
                    let (kind, body) = self.reply_to(&frame);
                    reply(stream, &frame, kind, body).await;
                }
                other => panic!("unexpected display daemon frame {other:?}"),
            }
        }
    }

    fn reply_to(&self, frame: &Frame) -> (FrameType, Vec<u8>) {
        let body: Value = serde_json::from_slice(&frame.body).unwrap();
        let limits = DisplayLimits::new(16_384, 3_145_728, 16_384, 0);
        let mut state = self.state.lock();
        let response = match body["op"].as_str().or(body["name"].as_str()) {
            Some("catalog.list") => {
                state
                    .lists
                    .push(body["module_id"].as_str().map(str::to_owned));
                let modules = Value::from(state.modules.clone());
                if state.old_daemon {
                    aft_base::subc_fake::old_catalog_reply(state.generation, &modules)
                } else {
                    aft_base::subc_fake::catalog_reply(&body, state.generation, &modules)
                }
            }
            Some("route.open") => {
                let module = body["target"]["module_id"].as_str().unwrap();
                assert!(state
                    .modules
                    .iter()
                    .any(|entry| entry["module_id"] == module));
                state.opens.push(module.to_owned());
                json!({"op":"route.open","route_channel":state.opens.len(),"route_epoch":1})
            }
            Some("role.describe") => {
                state.describes += 1;
                json!({"tool_display":limits})
            }
            Some("display.write") => {
                if std::mem::take(&mut state.close_on_write) {
                    return (FrameType::Goodbye, vec![]);
                }
                let write: DisplayWrite =
                    serde_json::from_value(body["arguments"].clone()).unwrap();
                validate_write(&write, &limits).unwrap();
                state.writes.push((frame.header.channel, write.call_key));
                json!({"result":"stored"})
            }
            other => panic!("unexpected display daemon request {other:?}: {body}"),
        };
        (FrameType::Response, serde_json::to_vec(&response).unwrap())
    }
}

async fn reply(stream: &mut TcpStream, request: &Frame, kind: FrameType, body: Vec<u8>) {
    let header = &request.header;
    let frame = Frame::build_with_version(
        header.ver,
        kind,
        header.flags,
        header.channel,
        header.epoch,
        header.corr,
        body,
    )
    .unwrap();
    subc_transport::write_frame(stream, &frame).await.unwrap();
}

fn other_module() -> Value {
    json!({"module_id":"o","state":"running","roles":[],"control_ops":[]})
}

fn provider(id: &str) -> Value {
    json!({"module_id":id,"ready":true,"state":"running","roles":[],"control_ops":[],
        "capabilities":{"provides":["tool-display/v1"],"requires":[],"must_never_reach":[]}})
}

struct Fixture {
    client: Arc<SubcConsumer>,
    list: Arc<ModuleList>,
    daemon: Arc<Daemon>,
    task: tokio::task::JoinHandle<()>,
    _dir: tempfile::TempDir,
    provider: DisplayProvider,
    limits: parking_lot::Mutex<DisplayLimits>,
}

impl Fixture {
    async fn new(modules: Vec<Value>) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("connection.json");
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        connection_file::write_atomic(
            &path,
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
        let daemon = Arc::new(Daemon::default());
        daemon.state.lock().modules = modules;
        let task = tokio::spawn(daemon.clone().serve(listener));
        let client = SubcConsumer::connect(&path, ConsumerOptions::default())
            .await
            .unwrap();
        let list = Arc::new(ModuleList::default());
        Self {
            client: Arc::new(client),
            provider: DisplayProvider::new(Arc::clone(&list)),
            list,
            daemon,
            task,
            _dir: dir,
            limits: parking_lot::Mutex::new(outbox::ceilings()),
        }
    }

    async fn send(&mut self, entry: &outbox::Entry) -> bool {
        self.provider.send(&self.client, &self.limits, entry).await
    }

    async fn reconnect(&self) {
        let previous = self.client.current_epoch();
        self.daemon.disconnect.notify_one();
        self.daemon.disconnected.notified().await;
        // Drive the consumer's reconnect without listing the modules.
        self.client.server_describe().await.unwrap();
        assert_ne!(self.client.current_epoch(), previous);
    }

    fn publish_catalog(&self, modules: Vec<Value>) {
        let mut state = self.daemon.state.lock();
        state.modules = modules;
        state.generation += 1;
    }

    /// How often the whole module list was read.
    fn whole_lists(&self) -> usize {
        let state = self.daemon.state.lock();
        state.lists.iter().filter(|named| named.is_none()).count()
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        self.task.abort();
    }
}

fn queue(calls: &[&str], now: Instant) -> Outbox {
    let mut outbox = Outbox::new();
    for &call in calls {
        assert!(outbox.admit(
            Identity {
                runner: Principal::Reserved {
                    module_id: "runner".into(),
                },
                call_key: call.into(),
                schema_pin: test_record_pin("read"),
            },
            DisplayKind::Detail,
            json!({"text": call}),
            &outbox::ceilings(),
            now,
        ));
    }
    outbox
}

#[tokio::test]
async fn queued_entries_share_one_catalog_list_and_described_route() {
    let mut fixture = Fixture::new(vec![provider("display")]).await;
    let now = Instant::now();
    let mut outbox = queue(&["first", "second", "third"], now);
    while let Some(entry) = outbox.pop_due(now) {
        assert!(!fixture.send(&entry).await);
    }
    assert_eq!(fixture.whole_lists(), 1, "whole lists for three writes");
    let state = fixture.daemon.state.lock();
    assert_eq!(state.opens, ["display"]);
    assert_eq!(state.describes, 1);
    assert_eq!(
        state.writes,
        [
            (1, "first".into()),
            (1, "second".into()),
            (1, "third".into())
        ]
    );
}

#[tokio::test]
async fn second_claimant_blocks_writes_without_a_reconnect() {
    let mut fixture = Fixture::new(vec![provider("display-a")]).await;
    let epoch = fixture.client.current_epoch();
    let now = Instant::now();
    let mut outbox = queue(&["first", "waiting", "after"], now);
    assert!(!fixture.send(&outbox.pop_due(now).unwrap()).await);

    fixture.publish_catalog(vec![provider("display-a"), provider("display-b")]);
    assert_eq!(fixture.client.current_epoch(), epoch);
    let waiting = outbox.pop_due(now).unwrap();
    assert!(fixture.send(&waiting).await, "ambiguous write must wait");
    outbox.retry(waiting, now);
    assert_eq!(fixture.whole_lists(), 2);
    {
        let state = fixture.daemon.state.lock();
        assert_eq!(state.opens, ["display-a"]);
        assert_eq!(state.writes, [(1, "first".into())]);
    }

    fixture.publish_catalog(vec![provider("display-b")]);
    let then = now + Duration::from_secs(1);
    while let Some(entry) = outbox.pop_due(then) {
        assert!(!fixture.send(&entry).await);
    }
    assert_eq!(fixture.whole_lists(), 3);
    let state = fixture.daemon.state.lock();
    assert_eq!(state.opens, ["display-a", "display-b"]);
    assert_eq!(
        state.writes,
        [
            (1, "first".into()),
            (2, "after".into()),
            (2, "waiting".into())
        ]
    );
}

#[tokio::test]
async fn a_running_catalog_watch_spares_every_request_for_the_list() {
    let mut fixture = Fixture::new(vec![provider("display")]).await;
    let now = Instant::now();
    let mut outbox = queue(&["first", "second", "third"], now);
    assert!(!fixture.send(&outbox.pop_due(now).unwrap()).await);

    let watch = fixture.list.watch(0);
    assert!(!fixture.send(&outbox.pop_due(now).unwrap()).await);
    assert_eq!(fixture.daemon.state.lock().lists, [None]);

    // Without the watch the route stays, but the daemon is asked before each
    // write whether the list is still the same.
    drop(watch);
    assert!(!fixture.send(&outbox.pop_due(now).unwrap()).await);
    let state = fixture.daemon.state.lock();
    assert_eq!(state.lists.len(), 2);
    assert_eq!(state.opens, ["display"]);
}

#[tokio::test]
async fn a_display_server_that_just_started_is_found_before_the_watch_reports_it() {
    let mut fixture = Fixture::new(vec![]).await;
    let now = Instant::now();
    let mut outbox = queue(&["waiting"], now);
    fixture.list.current(&fixture.client).await.unwrap();
    let _watch = fixture.list.watch(0);
    assert!(fixture.list.watched().is_some());

    fixture.publish_catalog(vec![provider("display")]);
    // The kept list, which the watch still calls current, has no display server.
    // The writer asks the daemon before it holds the record back.
    let waiting = outbox.pop_due(now).unwrap();
    assert!(!fixture.send(&waiting).await);
    assert_eq!(fixture.daemon.state.lock().opens, ["display"]);
}

#[tokio::test]
async fn an_older_daemon_without_narrowed_lists_still_gets_the_records() {
    let mut fixture = Fixture::new(vec![provider("display"), other_module()]).await;
    fixture.daemon.state.lock().old_daemon = true;
    let now = Instant::now();
    let mut outbox = queue(&["first", "second"], now);
    while let Some(entry) = outbox.pop_due(now) {
        assert!(!fixture.send(&entry).await);
    }
    let state = fixture.daemon.state.lock();
    assert_eq!(state.opens, ["display"]);
    assert_eq!(state.writes.len(), 2);
}

#[tokio::test]
async fn reconnect_lists_the_new_catalog_before_the_next_write() {
    let mut fixture = Fixture::new(vec![provider("old-display")]).await;
    let now = Instant::now();
    let mut outbox = queue(&["first", "second"], now);
    assert!(!fixture.send(&outbox.pop_due(now).unwrap()).await);

    // The old module is still listed without its declaration. It would make
    // the new catalog ambiguous if the old running declaration carried over.
    fixture.daemon.state.lock().modules = vec![
        json!({"module_id":"old-display","state":"restarting","roles":[],"control_ops":[]}),
        provider("new-display"),
    ];
    fixture.reconnect().await;
    assert!(!fixture.send(&outbox.pop_due(now).unwrap()).await);
    assert_eq!(fixture.whole_lists(), 2);
    let state = fixture.daemon.state.lock();
    assert_eq!(state.opens, ["old-display", "new-display"]);
    assert_eq!(state.writes, [(1, "first".into()), (2, "second".into())]);
}

#[tokio::test]
async fn a_closed_route_forces_resolution_before_the_next_pending_entry() {
    let mut fixture = Fixture::new(vec![provider("display")]).await;
    let epoch = fixture.client.current_epoch();
    let now = Instant::now();
    let mut outbox = queue(&["first", "interrupted", "next"], now);
    assert!(!fixture.send(&outbox.pop_due(now).unwrap()).await);

    fixture.daemon.state.lock().close_on_write = true;
    let interrupted = outbox.pop_due(now).unwrap();
    assert!(fixture.send(&interrupted).await);
    outbox.retry(interrupted, now);
    assert!(!fixture.send(&outbox.pop_due(now).unwrap()).await);
    let entry = outbox.pop_due(now + Duration::from_secs(1)).unwrap();
    assert_eq!(entry.attempts, 1);
    assert!(!fixture.send(&entry).await);

    assert_eq!(fixture.client.current_epoch(), epoch);
    assert_eq!(fixture.whole_lists(), 1, "the modules are the same");
    let state = fixture.daemon.state.lock();
    assert_eq!(state.opens, ["display", "display"]);
    assert_eq!(state.describes, 2);
    assert_eq!(
        state.writes,
        [
            (1, "first".into()),
            (2, "next".into()),
            (2, "interrupted".into())
        ]
    );
}

#[tokio::test]
async fn unresolved_provider_is_listed_again_when_the_entry_retries() {
    let mut fixture = Fixture::new(vec![]).await;
    let epoch = fixture.client.current_epoch();
    let now = Instant::now();
    let mut outbox = queue(&["waiting"], now);
    let waiting = outbox.pop_due(now).unwrap();
    assert!(fixture.send(&waiting).await);
    assert!(fixture.send(&waiting).await);
    assert_eq!(fixture.whole_lists(), 1, "a retry asks for one module");
    outbox.retry(waiting, now);

    fixture.publish_catalog(vec![provider("display")]);
    assert!(
        !fixture
            .send(&outbox.pop_due(now + Duration::from_secs(1)).unwrap())
            .await
    );
    assert_eq!(fixture.client.current_epoch(), epoch);
    assert_eq!(fixture.whole_lists(), 2);
    let state = fixture.daemon.state.lock();
    assert_eq!(state.opens, ["display"]);
    assert_eq!(state.writes, [(1, "waiting".into())]);
}
