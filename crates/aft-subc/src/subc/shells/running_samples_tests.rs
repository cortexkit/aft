use super::*;
use crate::bash_background::registry::with_scope_spawn;
use crate::bash_background::shell_metadata::{self, ShellCall};
use crate::bash_background::{BashShell, HardKill, TaskSlot};
use crate::subc::shells::samples::{self, Case, RUNNING_OUTPUT, RUNNING_TASK, RUNNING_WATCH};
use crate::subc::wire::WriterFrame;
use serde::de::DeserializeOwned;
use std::io::Write;

const CHANNEL: u16 = 41;
const SESSION: &str = "session-alf";
const CALL: &str = "call-bash-9123456789abcdef";
const COMMAND: &str = concat!(
    r"exec 3<progress-gate; printf 'Starting… Preparing the foreground build.\n'; ",
    r"read -r _ <&3 && printf 'Still running: Waiting for foreground results.\n' && read -r _ <&3",
);

struct Client {
    service: Arc<Service>,
    identity: ManagementIdentity,
    metrics: Arc<DispatchPathMetrics>,
    tx: WriterSender,
    rx: tokio::sync::mpsc::Receiver<WriterFrame>,
}

impl Client {
    fn new(service: Arc<Service>) -> Self {
        let (tx, rx) = tokio::sync::mpsc::channel(16);
        Self {
            service,
            identity: ManagementIdentity {
                principal: Some(subc_protocol::Principal::Direct),
                operator_app: Some(subc_protocol::peer::OperatorApp::new("alfonso-desktop", 42)),
                harness: Some("operator".into()),
                ..Default::default()
            },
            metrics: Arc::new(DispatchPathMetrics::new()),
            tx,
            rx,
        }
    }

    async fn request(&self, corr: u64, method: &str, params: &Value) {
        let body = json!({"method": method, "params": params});
        let frame = Frame::build(
            FrameType::Request,
            subc_protocol::Flags(0),
            CHANNEL,
            1,
            corr,
            serde_json::to_vec(&body).unwrap(),
        )
        .unwrap();
        self.service
            .dispatch(&self.tx, &self.metrics, &frame, &self.identity, &body)
            .await
            .unwrap();
    }

    async fn receive(&mut self, corr: u64, ty: FrameType) -> WriterFrame {
        let frame = tokio::time::timeout(Duration::from_secs(30), self.rx.recv())
            .await
            .unwrap_or_else(|_| panic!("timed out receiving {ty:?} for correlation {corr}"))
            .unwrap();
        assert_eq!((frame.header.channel, frame.header.corr), (CHANNEL, corr));
        assert_eq!(frame.header.ty, ty, "{:?}", frame.body());
        frame
    }

    async fn data<T: DeserializeOwned>(&mut self, corr: u64) -> T {
        let frame = self.receive(corr, FrameType::StreamData).await;
        serde_json::from_slice(frame.body()).unwrap()
    }

    async fn cancel(&mut self, corr: u64) {
        assert!(self.service.cancel(route_key(CHANNEL, 1), corr).await);
        self.receive(corr, FrameType::StreamEnd).await;
    }

    async fn output(&mut self, corr: u64, task: &str, from: u64) -> (Case<[OutputFrame; 2]>, u64) {
        let mut params = json!({"task_id": task, "from_offset": {"stdout": from, "stderr": 0}});
        self.request(corr, "shells.output", &params).await;
        let mut start = self.data(corr).await;
        let OutputFrame::Start { task_id, .. } = &mut start else {
            panic!("expected output start, got {start:?}");
        };
        assert_eq!(task_id, task);
        *task_id = RUNNING_TASK.into();
        params["task_id"] = json!(RUNNING_TASK);
        let chunk = self.data(corr).await;
        let OutputFrame::Chunk { end_offset, .. } = chunk else {
            panic!("expected output chunk, got {chunk:?}");
        };
        self.cancel(corr).await;
        (
            Case::new("shells.output", params, [start, chunk]),
            end_offset,
        )
    }
}

fn normalize_row(row: &mut Row, task: &str, cwd: &std::path::Path, output_ms: u64) {
    assert_eq!(row.task_id, task);
    assert_eq!(row.cwd, cwd.to_str().unwrap());
    assert_eq!(
        (row.kind.as_str(), row.state.as_str()),
        ("foreground", "running")
    );
    assert_eq!(row.session.as_deref(), Some(SESSION));
    assert_eq!(row.call_id.as_deref(), Some(CALL));
    assert_eq!(row.holder.agent_id.as_deref(), Some("agent-alf"));
    row.task_id = RUNNING_TASK.into();
    row.cwd = "/work/project".into();
    row.started_at_ms = 1_800_000_000_000;
    row.last_output_at_ms = Some(output_ms);
}

#[tokio::test]
#[ignore = "records the committed running samples from a live foreground shell"]
async fn shells_v1_record_running_samples() {
    let (dir, ctx, executor, app) = status_context();
    let root = dir.path().canonicalize().unwrap();
    let gate_path = root.join("progress-gate");
    assert!(std::process::Command::new("mkfifo")
        .arg(&gate_path)
        .status()
        .unwrap()
        .success());
    // Keep the FIFO open for both reads. Dropping the test's writer on failure
    // unblocks the shell as well, so it cannot wait indefinitely.
    let mut gate = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(gate_path)
        .unwrap();

    let scope = stamp("running-sample-head", false);
    let key = ScopeKey::from_stamp(&scope);
    let db = ctx.db().unwrap();
    {
        let conn = db.lock().unwrap();
        crate::db::access_grants::register_scope(&conn, &key, None, &ctx.config()).unwrap();
        crate::db::access_grants::register_agent(&conn, &key, "agent-alf", true).unwrap();
    }
    let registry = ctx.bash_background();
    let mut changes = shell_metadata::subscribe();
    let task = with_scope_spawn(Some(scope), || {
        let _call = shell_metadata::enter(ShellCall {
            description: Some("Print foreground progress".into()),
            session: SESSION.into(),
            call_id: Some(CALL.into()),
            kind: "foreground".into(),
        });
        crate::bash_background::with_call_key(Some(CALL.into()), || {
            registry.spawn_with_shell_in_slot(
                crate::sandbox_spawn::SpawnPlan::Unsandboxed,
                COMMAND,
                BashShell::Bash,
                aft_engine::test_bridge::bash_remote::resolve_posix_shell(),
                SESSION.into(),
                root.clone(),
                HashMap::new(),
                HardKill::After(Duration::from_secs(30)),
                None,
                root.join("store"),
                TaskSlot::Foreground,
                false,
                false,
                Some(root.clone()),
            )
        })
    })
    .unwrap();

    // The watchdog reports new output only while someone watches the list.
    let viewers = Arc::<ShellViewers>::default();
    registry.share_shell_viewers(&viewers);
    let _viewer = viewers.watch();
    // Start the watch only after the capture contains the first line.
    tokio::time::timeout(Duration::from_secs(15), async {
        while !registry
            .shell_snapshots()
            .iter()
            .any(|snap| snap.metadata.task_id == task && snap.stdout == 44)
        {
            changes.changed().await.unwrap();
        }
    })
    .await
    .expect("first foreground line was not captured");

    let mut client = Client::new(Service::new(app, executor));
    let watch_params = json!({});
    client.request(1, "shells.watch", &watch_params).await;
    let mut initial = client.data(1).await;
    let WatchFrame::Resync {
        rows,
        cursor: Some(cursor),
        ..
    } = &mut initial
    else {
        panic!("expected watch resync, got {initial:?}");
    };
    let [row] = rows.as_mut_slice() else {
        panic!("expected one foreground row");
    };
    let first_time = row.last_output_at_ms.unwrap();
    normalize_row(row, &task, &root, 1_800_000_000_250);
    *cursor = "watch-1".into();
    let (first, end) = client.output(2, &task, 0).await;
    assert_eq!(row.output_bytes.stdout, end + 32);

    writeln!(gate, "continue").unwrap();
    let mut updated = client.data(1).await;
    let WatchFrame::Upsert { row, cursor } = &mut updated else {
        panic!("expected watch upsert, got {updated:?}");
    };
    assert!(row.last_output_at_ms.unwrap() > first_time);
    normalize_row(row, &task, &root, 1_800_000_000_500);
    *cursor = "watch-2".into();
    let (second, end) = client.output(3, &task, end).await;
    assert_eq!(row.output_bytes.stdout, end + 32);
    client.cancel(1).await;
    client.service.stop();
    writeln!(gate, "exit").unwrap();

    let dir = samples::directory();
    let watch = Case::new("shells.watch", watch_params, [initial, updated]);
    std::fs::write(dir.join(RUNNING_WATCH), samples::bytes(&watch)).unwrap();
    std::fs::write(dir.join(RUNNING_OUTPUT), samples::bytes(&[first, second])).unwrap();
    samples::write_checksums(&dir);
}
