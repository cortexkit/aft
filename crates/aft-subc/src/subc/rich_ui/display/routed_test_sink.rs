use super::*;
use tokio::sync::mpsc;

type Snapshot = (DisplayKind, Value);
// Route replies and bash exit observers publish from different threads.
static SINKS: LazyLock<Mutex<HashMap<String, mpsc::UnboundedSender<Snapshot>>>> =
    LazyLock::new(Default::default);

pub(super) fn active() -> bool {
    !SINKS.lock().unwrap().is_empty()
}

pub(super) fn contains(capture_key: &str) -> bool {
    SINKS.lock().unwrap().contains_key(capture_key)
}

pub(super) fn publish(capture_key: &str, snapshots: &[Snapshot]) -> bool {
    let Some(sink) = SINKS.lock().unwrap().get(capture_key).cloned() else {
        return false;
    };
    for snapshot in snapshots {
        let _ = sink.send(snapshot.clone());
    }
    true
}

pub(in crate::subc) struct RoutedTestSink {
    capture_key: String,
    writes: mpsc::UnboundedReceiver<Snapshot>,
}

impl RoutedTestSink {
    pub(in crate::subc) fn capture(
        ledger_key: &crate::db::call_ledger::Key,
        route: &crate::subc::RouteIdentity,
        call: &subc_protocol::tool_call::ToolCallRequest,
    ) -> Self {
        let capture_key = key(ledger_key);
        let (sink, writes) = mpsc::unbounded_channel();
        assert!(SINKS
            .lock()
            .unwrap()
            .insert(capture_key.clone(), sink)
            .is_none());
        register(ledger_key, route, call);
        Self {
            capture_key,
            writes,
        }
    }

    pub(in crate::subc) async fn next_summary(&mut self, expected: DisplayKind) -> Value {
        tokio::time::timeout(Duration::from_secs(10), async {
            while let Some((kind, body)) = self.writes.recv().await {
                if kind != DisplayKind::Detail {
                    assert_eq!(kind, expected, "out of order display write: {body}");
                    return body;
                }
            }
            panic!("display sink closed before {expected:?}");
        })
        .await
        .unwrap_or_else(|_| panic!("no {expected:?} display write for {}", self.capture_key))
    }
}

impl Drop for RoutedTestSink {
    fn drop(&mut self) {
        SINKS.lock().unwrap().remove(&self.capture_key);
        CALLS.lock().unwrap().remove(&self.capture_key);
    }
}
