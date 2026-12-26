use super::*;
use crate::subc_fake::ListDaemon;
use serde_json::{json, Value};
use subc_client_rs::ConsumerOptions;

/// A daemon that lists `modules`, and its connection file.
async fn start(modules: Vec<Value>) -> (Arc<ListDaemon>, tempfile::TempDir, PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("connection.json");
    let daemon = ListDaemon::start(&path, modules).await;
    (daemon, dir, path)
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
    let (daemon, _dir, path) = start(modules(None)).await;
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
    let (daemon, _dir, path) = start(modules(None)).await;
    daemon.ignore_the_named_module();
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
    let (daemon, _dir, path) = start(modules(None)).await;
    let list = Arc::new(ModuleList::default());
    let consumer = connect(&path).await;
    daemon.hold_next();
    let ask = || {
        let (list, consumer) = (Arc::clone(&list), Arc::clone(&consumer));
        tokio::spawn(async move { list.current(&consumer).await.unwrap().generation })
    };
    let first = ask();
    daemon.held().await;
    let others: Vec<_> = (0..8).map(|_| ask()).collect();
    // All of them have to be waiting before the first answer arrives.
    while list.clock.load(Ordering::Relaxed) < 10 {
        tokio::task::yield_now().await;
    }
    daemon.release();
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
    let (daemon, _dir, path) = start(modules(Some("run-a"))).await;
    let list = ModuleList::default();
    let consumer = connect(&path).await;
    list.current(&consumer).await.unwrap();
    let epoch = consumer.current_epoch();

    // A restarted daemon counts from the start and can reach the same number
    // with other modules.
    daemon.replace_modules(modules(Some("run-b")).split_off(1));
    daemon.disconnect();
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
        let (daemon, _dir, path) = start(modules(run)).await;
        let list = ModuleList::default();
        let first = connect(&path).await;
        list.current(&first).await.unwrap();
        let second = connect(&path).await;
        list.current(&second).await.unwrap();
        assert_eq!(daemon.requests(), expected, "run: {run:?}");
    }

    let (daemon, _dir, path) = start(modules(Some("run-a"))).await;
    let list = ModuleList::default();
    let first = connect(&path).await;
    list.current(&first).await.unwrap();
    daemon.replace_modules(modules(Some("run-b")));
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
    let (daemon, _dir, path) = start(modules(None)).await;
    let list = Arc::new(ModuleList::default());
    let consumer = connect(&path).await;
    let generation = list.current(&consumer).await.unwrap().generation;
    assert!(list.watched().is_none(), "nothing is watching");
    assert_eq!(list.announced(), None);

    let watch = list.watch(generation);
    assert_eq!(list.watched().unwrap().generation, generation);
    // Only the same number counts, also when a smaller one is announced.
    for other in [generation + 1, generation.wrapping_sub(1)] {
        watch.announced(other);
        assert!(list.watched().is_none());
        assert_eq!(list.announced(), Some(other));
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
