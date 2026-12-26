use super::*;
use crate::subc_fake::{catalog_reply, old_catalog_reply, server_describe_reply};
use serde_json::{json, Value};
use subc_client_rs::ConsumerOptions;
use subc_protocol::{Frame, FrameType};
use subc_transport::connection_file::{self, ConnectionInfo, Endpoint};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Notify;

const VERSION: &str = "0.39.0";
const KEY: [u8; subc_transport::KEY_LEN] = [0x42; subc_transport::KEY_LEN];
const DAEMON_ID: [u8; subc_transport::DAEMON_ID_LEN] = [0x24; subc_transport::DAEMON_ID_LEN];

/// A daemon that counts its `catalog.list` requests by the module they name.
#[derive(Default)]
struct Daemon {
    state: Mutex<Served>,
    disconnect: Notify,
    held: Notify,
    release: Notify,
}

#[derive(Default)]
struct Served {
    generation: u64,
    modules: Vec<Value>,
    /// Ignore `module_id`, as a daemon that predates it.
    old: bool,
    hold_next: bool,
    requests: Vec<Option<String>>,
}

impl Daemon {
    async fn start(modules: Vec<Value>) -> (Arc<Self>, tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        }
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
        let daemon = Arc::new(Self::default());
        daemon.publish(modules);
        let serving = Arc::clone(&daemon);
        tokio::spawn(async move {
            loop {
                let (stream, _) = listener.accept().await.unwrap();
                let serving = Arc::clone(&serving);
                tokio::spawn(async move {
                    tokio::select! {
                        () = serving.connection(stream) => {},
                        () = serving.disconnect.notified() => {},
                    }
                });
            }
        });
        (daemon, dir, path)
    }

    async fn connection(&self, mut stream: TcpStream) {
        subc_transport::authenticate_server(
            &mut stream,
            &KEY,
            &DAEMON_ID,
            VERSION,
            Duration::from_secs(5),
        )
        .await
        .unwrap();
        while let Ok(Some(frame)) = subc_transport::read_frame(&mut stream).await {
            if frame.header.ty != FrameType::Request {
                continue;
            }
            let reply = match server_describe_reply(&frame) {
                Some(reply) => reply,
                None => self.list(&frame).await,
            };
            subc_transport::write_frame(&mut stream, &reply)
                .await
                .unwrap();
        }
    }

    async fn list(&self, frame: &Frame) -> Frame {
        let request: Value = serde_json::from_slice(&frame.body).unwrap();
        assert_eq!(request["op"], "catalog.list");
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
        let body = if state.old {
            old_catalog_reply(state.generation, &modules)
        } else {
            catalog_reply(&request, state.generation, &modules)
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

    fn publish(&self, modules: Vec<Value>) {
        let mut state = self.state.lock();
        state.modules = modules;
        state.generation += 1;
    }

    /// The modules named by the requests since the last call.
    fn requests(&self) -> Vec<Option<String>> {
        std::mem::take(&mut self.state.lock().requests)
    }
}

async fn connect(path: &Path) -> Arc<SubcConsumer> {
    Arc::new(
        SubcConsumer::connect(path, ConsumerOptions::default())
            .await
            .unwrap(),
    )
}

/// `small` is the entry with the least in it, and so the one to confirm with.
fn modules(run: Option<&str>) -> Vec<Value> {
    ["small", "a-module-with-a-longer-name"]
        .into_iter()
        .map(|id| {
            let mut module = json!({"module_id":id, "state":"running", "roles":[],
                "control_ops":["one"], "capabilities":{"provides":["wanted/v1"],"requires":[]}});
            if let Some(run) = run {
                module["incarnation"] = json!(run);
                module["spawn"] = json!(7);
            }
            module
        })
        .collect()
}

fn ids(listing: &Listing) -> Vec<&str> {
    listing
        .modules
        .iter()
        .map(|entry| entry.module_id.as_str())
        .collect()
}

fn whole() -> Option<String> {
    None
}

fn narrowed() -> Option<String> {
    Some("small".into())
}

#[tokio::test]
async fn the_whole_list_is_read_again_only_when_it_changed() {
    let (daemon, _dir, path) = Daemon::start(modules(None)).await;
    let list = ModuleList::default();
    let consumer = connect(&path).await;

    let first = list.current(&consumer).await.unwrap();
    assert_eq!(ids(&first), ["small", "a-module-with-a-longer-name"]);
    assert!(first.modules[0].control_ops.is_empty(), "bulk is dropped");
    assert!(first.modules[0].capabilities.is_some());
    list.current(&consumer).await.unwrap();
    assert_eq!(daemon.requests(), [whole(), narrowed()]);

    // A module that has just come up is seen by the next question.
    let mut more = modules(None);
    more.push(json!({"module_id":"new","state":"running","roles":[],"control_ops":[]}));
    daemon.publish(more);
    let second = list.current(&consumer).await.unwrap();
    assert!(ids(&second).contains(&"new"));
    assert_eq!(daemon.requests(), [narrowed(), whole()]);
}

#[tokio::test]
async fn an_older_daemon_that_ignores_the_narrowing_still_works() {
    let (daemon, _dir, path) = Daemon::start(modules(None)).await;
    daemon.state.lock().old = true;
    let list = ModuleList::default();
    let consumer = connect(&path).await;
    list.current(&consumer).await.unwrap();

    daemon.publish(modules(None).split_off(1));
    let changed = list.current(&consumer).await.unwrap();
    assert_eq!(ids(&changed), ["a-module-with-a-longer-name"]);
    // The answer to the narrowed request was the whole list already.
    assert_eq!(daemon.requests(), [whole(), narrowed()]);

    let wanted = listed_module(&consumer, "a-module-with-a-longer-name").await;
    assert!(wanted.unwrap().is_some());
    let other = listed_module(&consumer, "small").await.unwrap();
    assert!(other.is_none(), "another module's entry was taken for it");
}

#[tokio::test]
async fn callers_that_come_together_share_one_whole_list() {
    let (daemon, _dir, path) = Daemon::start(modules(None)).await;
    let list = Arc::new(ModuleList::default());
    let consumer = connect(&path).await;
    daemon.state.lock().hold_next = true;
    let ask = || {
        let (list, consumer) = (Arc::clone(&list), Arc::clone(&consumer));
        tokio::spawn(async move { list.current(&consumer).await.unwrap().generation })
    };
    let first = ask();
    daemon.held.notified().await;
    let others: Vec<_> = (0..8).map(|_| ask()).collect();
    // All of them have to be waiting before the first answer arrives.
    while list.clock.load(Ordering::Relaxed) < 10 {
        tokio::task::yield_now().await;
    }
    daemon.release.notify_one();
    first.await.unwrap();
    for other in others {
        other.await.unwrap();
    }
    // The first answer may be older than the later questions. One narrowed
    // request, sent after all of them, settles that for everybody.
    assert_eq!(daemon.requests(), [whole(), narrowed()]);
}

#[tokio::test]
async fn a_reconnect_ends_the_copy_even_when_the_number_is_the_same() {
    let (daemon, _dir, path) = Daemon::start(modules(Some("run-a"))).await;
    let list = ModuleList::default();
    let consumer = connect(&path).await;
    list.current(&consumer).await.unwrap();
    let epoch = consumer.current_epoch();

    // A restarted daemon counts from the start and can reach the same number
    // with other modules.
    daemon.state.lock().modules = modules(Some("run-b")).split_off(1);
    daemon.disconnect.notify_one();
    while consumer.current_epoch() == epoch {
        let _ = consumer.server_describe().await;
        tokio::task::yield_now().await;
    }
    daemon.requests();
    let after = list.current(&consumer).await.unwrap();
    assert_eq!(ids(&after), ["a-module-with-a-longer-name"]);
    assert_eq!(daemon.requests(), [whole()]);
}

#[tokio::test]
async fn a_new_connection_confirms_the_copy_only_for_the_same_daemon_run() {
    for (run, expected) in [
        (Some("run-a"), vec![whole(), narrowed()]),
        // Without the name of the run, the same number proves nothing.
        (None, vec![whole(), narrowed(), whole()]),
    ] {
        let (daemon, _dir, path) = Daemon::start(modules(run)).await;
        let list = ModuleList::default();
        let first = connect(&path).await;
        list.current(&first).await.unwrap();
        let second = connect(&path).await;
        list.current(&second).await.unwrap();
        assert_eq!(daemon.requests(), expected, "run: {run:?}");
    }

    let (daemon, _dir, path) = Daemon::start(modules(Some("run-a"))).await;
    let list = ModuleList::default();
    let first = connect(&path).await;
    list.current(&first).await.unwrap();
    daemon.state.lock().modules = modules(Some("run-b"));
    let second = connect(&path).await;
    list.current(&second).await.unwrap();
    assert_eq!(daemon.requests(), [whole(), narrowed(), whole()]);

    drop((first, second));
    list.current(&connect(&path).await).await.unwrap();
    assert_eq!(
        daemon.requests(),
        [whole()],
        "nobody is left who can vouch for the copy"
    );
}

#[tokio::test]
async fn a_watch_answers_without_a_request_until_it_reports_a_change_or_ends() {
    let (daemon, _dir, path) = Daemon::start(modules(None)).await;
    let list = Arc::new(ModuleList::default());
    let consumer = connect(&path).await;
    let generation = list.current(&consumer).await.unwrap().generation;
    assert!(list.watched().is_none(), "nothing is watching");
    assert!(!list.changed_since(generation));

    let watch = list.watch(generation);
    assert_eq!(list.watched().unwrap().generation, generation);
    // Only the same number counts, also when a smaller one is announced.
    for other in [generation + 1, generation.wrapping_sub(1)] {
        watch.announced(other);
        assert!(list.watched().is_none());
        assert!(list.changed_since(generation));
    }
    watch.announced(generation);
    assert!(list.watched().is_some());
    assert_eq!(daemon.requests(), [whole()]);

    drop(watch);
    assert!(list.watched().is_none());
    list.current(&consumer).await.unwrap();
    assert_eq!(
        daemon.requests(),
        [whole()],
        "the copy ended with the watch"
    );
}
