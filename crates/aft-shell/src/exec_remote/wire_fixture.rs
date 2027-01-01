//! A minimal authenticated daemon fixture: no execution, local fallback,
//! snapshots, or runner framing. It can lose accepted jobs and return unknown
//! refusal reasons, just like the executor's caller contract permits.
use super::{types::*, *};
use serde_json::{json, Value};
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use subc_protocol::{Frame, FrameType, ModuleHelloAckBody, PROTOCOL_VERSION};

// Protocol 0.34 clients require numeric daemon versions of at least 0.39.0
// before sending project-free opens. Keep this stand-in's metadata compatible
// so its scripts exercise executor traffic rather than the version refusal.
const FAKE_DAEMON_VERSION: &str = "0.39.0";

pub fn id() -> Uuid {
    "0192a64a-1234-7000-8000-000000000001".parse().unwrap()
}

fn offline_refusal() -> StreamRecord {
    StreamRecord::Terminal(
        TerminalRecord::new(
            id(),
            Outcome::RefusedBeforeStart {
                reason: RefusalReason::NetworkUnsupported,
            },
            0,
            0,
            0,
        )
        .with_ran(Ran::None),
    )
}

pub fn cancel_exit_status_unknown_terminal() -> TerminalRecord {
    // The captured tree hash is redacted; its value supplies no process-liveness proof.
    serde_json::from_value(json!({
        "job_id": "01a16b6f-5136-775f-a4f9-0ff89d117615",
        "outcome": {"type": "outcome_unknown"},
        "killed": "cancel",
        "wall_ms": 61620,
        "queue_wait_ms": 27,
        "bundle_bytes": 487115,
        "ran": "remote",
        "tree_hash": "f6be28c…",
        "workspace_changes": []
    }))
    .unwrap()
}

/// The terminal record of a published `crate-local-server-reports-*` vector
/// (see `fixtures/SOURCE.md`), after checking its bytes against the published
/// SHA-256. Its job ID is [`id`].
pub fn report_vector(name: &str) -> TerminalRecord {
    use sha2::{Digest, Sha256};
    let (jcs, sha): (&[u8], &str) = match name {
        "all" => (
            include_bytes!("fixtures/reports/crate-local-server-reports-all.jcs"),
            include_str!("fixtures/reports/crate-local-server-reports-all.sha256"),
        ),
        "unchanged" => (
            include_bytes!("fixtures/reports/crate-local-server-reports-unchanged.jcs"),
            include_str!("fixtures/reports/crate-local-server-reports-unchanged.sha256"),
        ),
        "older-runner" => (
            include_bytes!("fixtures/reports/crate-local-server-reports-older-runner.jcs"),
            include_str!("fixtures/reports/crate-local-server-reports-older-runner.sha256"),
        ),
        "detached-head" => (
            include_bytes!("fixtures/reports/crate-local-server-reports-detached-head.jcs"),
            include_str!("fixtures/reports/crate-local-server-reports-detached-head.sha256"),
        ),
        "truncated-untracked" => (
            include_bytes!("fixtures/reports/crate-local-server-reports-truncated-untracked.jcs"),
            include_str!("fixtures/reports/crate-local-server-reports-truncated-untracked.sha256"),
        ),
        other => panic!("no report vector {other:?}"),
    };
    assert_eq!(format!("{:x}", Sha256::digest(jcs)), sha.trim(), "{name}");
    let vector: Value = serde_json::from_slice(jcs).unwrap();
    let stream = vector["stream"].as_array().unwrap();
    assert_eq!(stream.len(), 1, "{name}");
    match serde_json::from_value(stream[0].clone()).unwrap() {
        StreamRecord::Terminal(terminal) => {
            assert_eq!(terminal.job_id, id());
            terminal
        }
        other => panic!("{name}: expected a terminal record, got {other:?}"),
    }
}

/// ck-motor's `queue_wait_exceeded` detail for a job that waited on its
/// workspace owner, in the runner's own layout: `waiting_on=<phase>; ...;
/// holders=[job=<id> workspace=<key> permits=<n> phase=<p> since_ms=<t>; ...]; ...`.
/// It lists every running job, so an unrelated job in another workspace
/// appears beside the owner.
pub fn queue_owner_detail(holder: Uuid) -> String {
    format!(
        "waiting_on=workspace owner; requested_permits=4; held_permits=8/16; accepted_ms=1000; holders=[job={holder} workspace=/work/task permits=4 phase=running since_ms=900; job=0192a64a-1234-7000-8000-0000000000bb workspace=/work/other permits=4 phase=running since_ms=950]; reservations=[]; heads_ahead=[]"
    )
}

/// ck-motor's terminal record for a job refused because its signer was briefly
/// unavailable, byte for byte as the runner sends it.
pub const SIGNER_REFUSAL_VECTOR: &str = r#"{"bundle_bytes":0,"job_id":"01a16152-22ae-71e6-9735-1905454c9804","outcome":{"reason":"runner_authentication_failed","type":"refused_before_start"},"queue_wait_ms":0,"ran":"none","refusal_detail":"runner_sign_unavailable","retry_after_ms":2000,"tree_hash":null,"type":"terminal","wall_ms":0,"workspace_changes":null}"#;

pub const UPLOAD_CANCEL_JOB_ID: &str = "01a29138-0ede-762a-b763-75a4c630ee72";

/// The terminal emitted by Remote Builds when cancellation beats its Run request.
const UPLOAD_CANCEL_TERMINAL: &[u8] = br#"{"type":"terminal","job_id":"01a29138-0ede-762a-b763-75a4c630ee72","outcome":{"type":"cancelled"},"refusal_detail":"cancelled before the Run was sent","wall_ms":0,"queue_wait_ms":0,"bundle_bytes":0,"ran":"none","tree_hash":null,"workspace_changes":null}"#;

/// [`SIGNER_REFUSAL_VECTOR`] with another refusal detail and retry hint. The
/// runner omits the hint field (it never sends null) when it gives none.
pub fn signer_refusal(detail: &str, retry_after_ms: Option<u64>) -> TerminalRecord {
    let mut value: Value = serde_json::from_str(SIGNER_REFUSAL_VECTOR).unwrap();
    value["refusal_detail"] = json!(detail);
    match retry_after_ms {
        Some(ms) => value["retry_after_ms"] = json!(ms),
        None => {
            value.as_object_mut().unwrap().remove("retry_after_ms");
        }
    }
    match serde_json::from_value(value).unwrap() {
        StreamRecord::Terminal(terminal) => terminal,
        other => panic!("expected a terminal record, got {other:?}"),
    }
}

#[derive(Clone, Copy)]
pub enum AdmissionCancel {
    Confirm,
    ReceiptOnly,
    Refuse,
}

#[derive(Clone, Copy)]
pub enum UploadCancel {
    LiveAndReplay,
    ReplayOnly,
    ReceiptOnly,
}

/// Records in one burst of [`Script::GatedOutput`]. A reader that has stopped
/// can hold the 128 records of its last pass, and its subscription buffers
/// `EVENT_BUFFER` more. The burst is larger than both together, so it always
/// overflows.
#[cfg_attr(not(unix), allow(dead_code))]
pub const OUTPUT_BURST: u64 = 200 + super::client::EVENT_BUFFER as u64;

// Several scenarios are constructed only by Unix remote-bash tests, but
// the same fixture interpreter also serves portable wire tests on Windows.
#[derive(Clone, Copy)]
pub enum Script {
    ReturnCapRefusal {
        code: &'static str,
        field: &'static str,
        max_bytes: Option<u64>,
        always: bool,
        after_accepted: bool,
    },
    SubmissionFreshReplyLost,
    SubmissionGapExpired {
        unknown: bool,
    },
    Submission {
        never_accepted: bool,
        mismatch: bool,
        always_unknown: bool,
        disconnect: bool,
    },
    Lost,
    Refused,
    /// Hold the first record until `acceptance_gate`, then refuse without Accepted.
    GatedPreStartRefusal {
        reason: &'static str,
        detail: Option<&'static str>,
    },
    Restart,
    Cancel,
    /// Keep an existing job's attach stream open until `exec.cancel` reaches it.
    AttachUntilCancelled,
    /// Hold the run stream open until cancellation; attach returns this terminal.
    CancelTerminal {
        terminal: fn() -> TerminalRecord,
        stderr: &'static str,
    },
    UploadCancel(UploadCancel),
    CancelTerminalGap,
    CancelRefused,
    MissingTerminal,
    KnownRefused,
    WorkspaceSetupRefused,
    RefusedWithDetail,
    Draining {
        refusals: u32,
        retry_after_ms: Option<u64>,
    },
    /// Accept a job into the queue, then refuse it when the runner drains.
    /// Attaching or replaying its submission key reads the stored refusal.
    QueuedThenDraining {
        /// Hide submission keys on the second connection and refuse its run too.
        unkeyed_retry: bool,
    },
    DiskFull {
        refusals: u32,
        retry_after_ms: Option<u64>,
    },
    /// Refuse the first `refusals` runs with [`signer_refusal`] for this detail
    /// and hint, sending no `Accepted`; later runs are accepted and exit 0.
    SignerRefused {
        refusals: u32,
        detail: &'static str,
        retry_after_ms: Option<u64>,
    },
    /// Refuse the first run as draining with hint `draining_after_ms`, the
    /// next `signer_refusals` runs with [`signer_refusal`] for
    /// `runner_sign_unavailable` with hint `signer_after_ms`, then accept
    /// later runs, which exit 0. No refusal sends `Accepted`.
    DrainingThenSigner {
        signer_refusals: u32,
        draining_after_ms: u64,
        signer_after_ms: u64,
    },
    FutureOutcome,
    Expired,
    Utf8,
    Deadline,
    AttachRefused,
    RetainedGap,
    PersistentTerminalGap,
    TransientTerminalGap,
    TerminalGapOnce,
    Continuous,
    /// Accepted, then output only when the test asks for it. Each release of
    /// `output_gate` sends one record of one byte, and each release of
    /// `completion_gate` sends [`OUTPUT_BURST`] of them at once. A request
    /// Cancel only detaches, as the executor's does. Attaching sends every
    /// record from the requested one on, and then the job's end.
    GatedOutput,
    GappedAttach,
    GappedCancel,
    AttachDisconnected,
    /// Accepted, then exited 0 with the published `all` report: changed files,
    /// changed Git state, untracked files and ignored writes.
    Reported,
    /// Accepted, then exited 0 with a terminal record that reports nothing
    /// about the workspace (no changed-file list).
    Plain,
    /// Copy one tracked file and report the bytes taken by this fake snapshot.
    CaptureCheckout {
        gated: bool,
    },
    /// Signal the file read via `output_gate`, then wait to send Accepted.
    CaptureCheckoutThenGate,
    /// A runner with a long queue: accepted at `position`, then queued for
    /// `queue` with no records, then one output record (it started), then
    /// after a further `run` it exits 0.
    Staged {
        position: u32,
        queue: Duration,
        run: Duration,
    },
    /// Accepted immediately; output and terminal each require a test release.
    GatedStages {
        position: u32,
    },
    /// Like `GatedStages`, but the runner also reports that the accepted job's
    /// machine is still being set up.
    PreparingHost,
    /// Gated output and terminal with the executor's detach-only request Cancel;
    /// only exec.cancel stops the job, independently of its observation.
    DetachSafeStages {
        position: u32,
    },
    /// Accepted, then refused before start (`unreachable`): the runner took
    /// the inputs but never ran the command.
    AcceptedThenRefused,
    /// Withhold the first stream record until `Daemon::acceptance_gate` is notified.
    GatedAcceptance,
    /// Like `GatedAcceptance`, but once released the runner accepts the job and
    /// at once reports it exited 0: a job that waited long for admission and
    /// then finished.
    GatedAcceptanceThenExit,
    /// Like `GatedAcceptanceThenExit`, but the first progress record already
    /// says that the job's files are copied.
    CopiedThenGatedAcceptance,
    /// Like `GatedAcceptance`, but once released the runner accepts the inputs
    /// and then refuses before the command starts.
    GatedAcceptanceThenRefused,
    /// Hold admission until released, then complete or refuse without running.
    GatedAdmission {
        refuse: bool,
    },
    /// Release acceptance separately from placement progress, optionally carrying
    /// a job id. Only exec.cancel stops the job; attach confirms it never ran.
    PlacementWait {
        job_id: bool,
    },
    PlacementCancelStalls {
        started: bool,
    },
    PlacementCancelStallsWithOutput,
    AcceptedCancelStalls,
    AcceptedCancelStallsWithOutput,
    AcceptedCancelWithGatedProof,
    GatedAdmissionBackstop {
        connect: bool,
        cancel: AdmissionCancel,
    },
    /// Delay route opening before the client can submit exec.run.
    GatedRoute,
    /// Drop the connection on the first `exec.run`, before any stream record:
    /// the runner never sends `Accepted`, so the caller cannot know the outcome.
    DropBeforeAccepted,
    /// Refuse once while draining, then gate the retry's first record.
    DrainingGatedAcceptance,
    NetworkGranted,
    NetworkUnknown,
    NetworkLost,
    NetworkUnsupported,
    Started,
    /// Keep the original run alive; restored callers may be refused before
    /// an attach finally returns output and a terminal (or an unknown outcome).
    RestartRunning {
        auth_refusals: u32,
        lost: bool,
    },
    Windows {
        code: Option<u32>,
        acknowledge: bool,
    },
    /// Omit the platform on acceptance; publish terminal proof only on attach after cancel.
    WindowsCancelTerminal(Option<fn() -> TerminalRecord>),
    WindowsCancelRetryAcks,
    WindowsCancelGatedAttach(fn() -> TerminalRecord),
    /// Send the terminal on the run stream but hold the cancel reply open.
    WindowsCancelOriginal {
        start_seq: Option<u64>,
    },
    WindowsCancelCompeting {
        start_seq: u64,
    },
    /// Accepted, then refused with `queue_wait_exceeded` while waiting on its
    /// workspace owner `holder`, with ck-motor's queue report as the detail.
    QueueWaitOwner {
        holder: Uuid,
    },
    /// Answer the run with this published chunked-return vector's records,
    /// after an acceptance when the vector has none. A replay vector starts
    /// past seq 0, so empty output stands in for the seqs before it. An
    /// attach replays the vector's records from the requested seq.
    ReturnVector(&'static str),
    ReturnVectorAttach {
        vector: &'static str,
        terminal: fn(&mut TerminalRecord),
    },
    /// Like `ReturnVector`, but the manifest echoes different workdir-relative
    /// paths and the terminal record lists changes relative to the checkout.
    ReturnVectorReporting {
        vector: &'static str,
        paths: &'static [&'static str],
        changed: &'static [&'static str],
        acknowledge_windows: bool,
    },
    /// Refuse the run with ck-motor's pinned final refusal for return_paths
    /// on a runner that does not copy files back.
    ReturnPathsUnsupported,
    /// Like `ReturnVector`, but nothing is sent, not even the acceptance,
    /// until `Daemon::acceptance_gate` is notified.
    GatedReturnVector(&'static str),
    /// The published expired replay reshaped as ck-motor sends it: its
    /// 10-byte file had one chunk, so the manifest follows at seq 4.
    MotorExpiredReplay,
    /// Answer with the records of a sample recorded for a caller on Windows.
    /// An attach gets those from the requested seq on.
    WindowsCaller(&'static str),
}

pub struct Daemon {
    pub(crate) connection: std::path::PathBuf,
    pub(crate) connections: Arc<std::sync::atomic::AtomicUsize>,
    pub(crate) log: Arc<Mutex<Vec<(subc_protocol::EnvelopeHeader, Value)>>>,
    pub(crate) acceptance_gate: Arc<tokio::sync::Notify>,
    pub(crate) output_gate: Arc<tokio::sync::Notify>,
    pub(crate) completion_gate: Arc<tokio::sync::Notify>,
    requests: Arc<tokio::sync::Notify>,
    server: tokio::task::JoinHandle<()>,
    _dir: tempfile::TempDir,
}

impl Daemon {
    pub async fn wait_for_requests(&self, method: &str, count: usize) {
        tokio::time::timeout(Duration::from_secs(30), async {
            loop {
                let notified = self.requests.notified();
                if self
                    .log
                    .lock()
                    .unwrap()
                    .iter()
                    .filter(|(_, body)| body["method"] == method)
                    .count()
                    >= count
                {
                    return;
                }
                notified.await;
            }
        })
        .await
        .expect("fake runner must receive the expected request");
    }
}

impl Drop for Daemon {
    fn drop(&mut self) {
        self.server.abort();
    }
}

pub async fn daemon(script: Script, claim: &str) -> Daemon {
    daemon_with_clients(script, claim, 1).await
}

pub async fn daemon_with_clients(script: Script, claim: &str, clients: usize) -> Daemon {
    daemon_with_capabilities(script, &[claim], clients).await
}

pub async fn daemon_with_capabilities(script: Script, claims: &[&str], clients: usize) -> Daemon {
    daemon_with_route_restart(script, claims, clients, None).await
}

#[derive(Clone, Copy)]
#[cfg_attr(not(test), allow(dead_code))]
pub(super) enum RouteRestart {
    BeforeRun,
    AfterAccepted,
}

fn motor_route_closed(epoch: u32) -> [Frame; 2] {
    let closing = Frame::build(
        FrameType::Push,
        subc_protocol::Flags(0),
        0,
        0,
        0,
        serde_json::to_vec(&json!({
            "op":"route.closed", "module_id":"executor-picked-by-capability",
            "channels":[40], "reason":"restart", "terminal":false,
        }))
        .unwrap(),
    )
    .unwrap();
    let goodbye = Frame::build(
        FrameType::Goodbye,
        subc_protocol::Flags(0),
        40,
        epoch,
        0,
        vec![],
    )
    .unwrap();
    [closing, goodbye]
}

pub(super) async fn daemon_with_route_restart(
    script: Script,
    claims: &[&str],
    clients: usize,
    restart: Option<RouteRestart>,
) -> Daemon {
    daemon_with_options(script, claims, clients, restart, |_| Catalog::default()).await
}

/// What the fake daemon lists at one moment.
#[derive(Clone, Copy)]
pub(super) struct Catalog {
    /// The executor's state.
    pub(super) state: Option<&'static str>,
    /// The daemon raises this with every change of its list.
    pub(super) generation: u64,
    /// Answer like a daemon that ignores the module a request names.
    pub(super) old_daemon: bool,
}

impl Default for Catalog {
    fn default() -> Self {
        Self {
            state: None,
            generation: 1,
            old_daemon: false,
        }
    }
}

#[cfg(test)]
pub(super) async fn daemon_with_catalog_states(
    states: (Option<&'static str>, Option<&'static str>),
) -> Daemon {
    daemon_with_options(
        Script::Utf8,
        &[super::client::CAPABILITY, SUBMISSION_KEY_CAPABILITY],
        1,
        None,
        move |route_epoch| Catalog {
            state: if route_epoch == 0 { states.0 } else { states.1 },
            generation: 1 + u64::from(route_epoch > 0),
            ..Catalog::default()
        },
    )
    .await
}

#[cfg(test)]
pub(super) async fn daemon_with_catalog(catalog: Arc<Mutex<Catalog>>) -> Daemon {
    daemon_with_options(
        Script::Utf8,
        &[super::client::CAPABILITY, SUBMISSION_KEY_CAPABILITY],
        1,
        Some(RouteRestart::AfterAccepted),
        move |_| *catalog.lock().unwrap(),
    )
    .await
}

#[rustfmt::skip]
async fn daemon_with_options(
    script: Script,
    claims: &[&str],
    clients: usize,
    restart: Option<RouteRestart>,
    mut catalog_now: impl FnMut(u32) -> Catalog + Send + 'static,
) -> Daemon {
    use subc_transport::connection_file::{self, ConnectionInfo, Endpoint, SCHEMA_VERSION};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let key = vec![0x42; subc_transport::KEY_LEN];
    let daemon_id = [0x24; subc_transport::DAEMON_ID_LEN];
    let log = Arc::new(Mutex::new(Vec::new()));
    let connections = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let server_connections = connections.clone();
    let server_log = Arc::clone(&log);
    let acceptance_gate = Arc::new(tokio::sync::Notify::new());
    let server_acceptance_gate = acceptance_gate.clone();
    let output_gate = Arc::new(tokio::sync::Notify::new());
    let server_output_gate = output_gate.clone();
    let completion_gate = Arc::new(tokio::sync::Notify::new());
    let server_completion_gate = completion_gate.clone();
    let requests = Arc::new(tokio::sync::Notify::new());
    let server_requests = requests.clone();
    let server_key = key.clone();
    let claims: Vec<String> = claims.iter().map(|claim| (*claim).to_string()).collect();

    let server = tokio::spawn(async move {
        let mut runs = 0;
        let mut retry_cancels = 0;
        let mut attaches = 0;
        let mut submission: Option<Value> = None;
        for client_index in 0..clients {
            let unkeyed_retry = matches!(script, Script::QueuedThenDraining { unkeyed_retry: true }) && client_index == 1;
            let (mut socket, _) = listener.accept().await.unwrap();
            server_connections.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            subc_transport::authenticate_server(
                &mut socket,
                &server_key,
                &daemon_id,
                FAKE_DAEMON_VERSION,
                Duration::from_secs(30),
            )
            .await
            .unwrap();
            let (mut reader, writer) = tokio::io::split(socket);
            let writer = Arc::new(tokio::sync::Mutex::new(writer));
            let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let output_sent = Arc::new(std::sync::atomic::AtomicU64::new(0));
            let mut producers = Vec::new();
            let mut cancelled = false;
            let mut upload_stream = None;
            let mut competing_start = None;
            let placement_cancelled = Arc::new(tokio::sync::Notify::new());
            let mut route_epoch = 0;
            let mut route_closed = false;
            let mut warming = false;
            while let Ok(Some(frame)) = subc_transport::read_frame(&mut reader).await {
                if let Some(reply) = aft_base::subc_fake::server_describe_reply(&frame) {
                    if subc_transport::write_frame(&mut *writer.lock().await, &reply)
                        .await
                        .is_err()
                    {
                        break;
                    }
                    continue;
                }
                let header = frame.header;
                let body: Value = serde_json::from_slice(&frame.body).unwrap_or(Value::Null);
                server_log.lock().unwrap().push((header, body.clone()));
                server_requests.notify_one();
                let raw_reply = |ty, bytes| {
                    Frame::build_with_version(
                        header.ver,
                        ty,
                        header.flags,
                        header.channel,
                        header.epoch,
                        header.corr,
                        bytes,
                    )
                    .unwrap()
                };
                let reply = |ty, value: Value| raw_reply(ty, serde_json::to_vec(&value).unwrap());
                let mut replies = Vec::new();
                match header.ty {
                FrameType::Hello => replies.push(reply(FrameType::HelloAck, serde_json::to_value(ModuleHelloAckBody {
                    negotiated_ver: PROTOCOL_VERSION, subc_ops: vec!["catalog.list".into()], subc_capabilities: vec![], storage: None, machine_id: None, resume_token: None,
                }).unwrap())),
                FrameType::Request if header.channel == 0 => match body["op"].as_str() {
                     Some("catalog.list") => {
                         // The first capability check after route.open is a
                         // barrier: the close is processed before exec.run sends.
                         if matches!(restart, Some(RouteRestart::BeforeRun)) && route_epoch == 1 && !route_closed {
                             replies.extend(motor_route_closed(route_epoch));
                             route_closed = true;
                             warming = true;
                         }
                           let provided = claims.iter().filter(|claim| !unkeyed_retry || claim.as_str() != SUBMISSION_KEY_CAPABILITY).collect::<Vec<_>>();
                           let mut module = json!({"module_id":"executor-picked-by-capability", "roles":[], "control_ops":[], "capabilities":{"provides":provided, "requires":[]}});
                           let now = catalog_now(route_epoch);
                           if let Some(state) = now.state {
                               module["state"] = json!(state);
                               module["ready"] = json!(state == "running");
                          }
                          let modules = json!([{"module_id":"neighbour", "roles":[], "control_ops":[]}, module]);
                          replies.push(reply(FrameType::Response, if now.old_daemon {
                              aft_base::subc_fake::old_catalog_reply(now.generation, &modules)
                          } else {
                              aft_base::subc_fake::catalog_reply(&body, now.generation, &modules)
                          }));
                     },
                    Some("route.open") if matches!(script, Script::GatedRoute) => {
                        let frame = reply(FrameType::Response, json!({"op":"route.open", "route_channel":40, "route_epoch":1}));
                        let writer = writer.clone();
                        let gate = server_acceptance_gate.clone();
                        producers.push(tokio::spawn(async move {
                            gate.notified().await;
                            let _ = subc_transport::write_frame(&mut *writer.lock().await, &frame).await;
                        }));
                    },
                     Some("route.open") if warming => {
                         warming = false;
                         replies.push(reply(FrameType::Error, json!({"code":"module_warming","message":"executor is warming"})));
                     },
                     Some("route.open") => {
                         route_epoch = if restart.is_some() { route_epoch + 1 } else { 1 };
                         route_closed = false;
                         replies.push(reply(FrameType::Response, json!({"op":"route.open", "route_channel":40, "route_epoch":route_epoch})));
                     },
                    _ => panic!("unexpected control request {body}"),
                },
                 FrameType::Request => {
                     if restart.is_some() {
                         assert!(!route_closed);
                         assert_eq!(header.epoch, route_epoch);
                     }
                     match body["method"].as_str().unwrap() {
                        "exec.run" if body["params"]["network"] == "offline"
                            && !claims.iter().any(|claim| claim == NETWORK_OFFLINE_CAPABILITY) => {
                            replies.push(reply(FrameType::StreamData, serde_json::to_value(offline_refusal()).unwrap()));
                            replies.push(reply(FrameType::StreamEnd, Value::Null));
                        }
                        "exec.run" if matches!(script, Script::CaptureCheckout { .. } | Script::CaptureCheckoutThenGate) => {
                            if matches!(script, Script::CaptureCheckout { gated: true }) {
                                server_acceptance_gate.notified().await;
                            }
                            let root = Path::new(body["params"]["workspace_key"].as_str().unwrap());
                            let bytes = std::fs::read(root.join("tracked.txt")).unwrap();
                            if matches!(script, Script::CaptureCheckoutThenGate) {
                                server_output_gate.notify_one();
                                server_acceptance_gate.notified().await;
                            }
                            for record in [
                                StreamRecord::Accepted(Accepted::new(id(), 1)),
                                StreamRecord::Output(Output::new(0, OutputStream::Stdout, BytePayload(bytes))),
                                StreamRecord::Terminal(TerminalRecord::new(id(), Outcome::Exit { code: 0 }, 0, 0, 0)),
                            ] {
                                replies.push(reply(FrameType::StreamData, serde_json::to_value(record).unwrap()));
                            }
                            replies.push(reply(FrameType::StreamEnd, Value::Null));
                        }
                        "exec.run" if matches!(script, Script::ReturnCapRefusal { .. }) => {
                            let Script::ReturnCapRefusal { code, field, max_bytes, always, after_accepted } = script else { unreachable!() };
                            runs += 1;
                            if runs == 1 || always {
                                if after_accepted {
                                    replies.push(reply(FrameType::StreamData, serde_json::to_value(StreamRecord::Accepted(Accepted::new(id(), 1))).unwrap()));
                                }
                                let mut detail = json!({"field":field});
                                if let Some(maximum) = max_bytes { detail["max_bytes"] = json!(maximum); }
                                replies.push(reply(FrameType::Error, json!({"code":code,"message":"return cap refused","detail":detail})));
                            } else {
                                let records = super::return_vector_fixture::return_vector_records("two-files-one-empty");
                                if !matches!(records.first(), Some(StreamRecord::Accepted(_))) {
                                    replies.push(reply(FrameType::StreamData, serde_json::to_value(StreamRecord::Accepted(Accepted::new(id(), 1))).unwrap()));
                                }
                                let first_seq = records.iter().find_map(|record| match record {
                                    StreamRecord::ReturnChunk(chunk) => Some(chunk.seq),
                                    StreamRecord::ReturnManifest(manifest) => Some(manifest.seq),
                                    _ => None,
                                }).unwrap_or(0);
                                for seq in 0..first_seq {
                                    replies.push(reply(FrameType::StreamData, serde_json::to_value(StreamRecord::Output(Output::new(seq, OutputStream::Stdout, BytePayload(Vec::new())))).unwrap()));
                                }
                                for record in records {
                                    replies.push(reply(FrameType::StreamData, serde_json::to_value(record).unwrap()));
                                }
                                replies.push(reply(FrameType::StreamEnd, Value::Null));
                            }
                        }
                        method @ ("exec.run" | "exec.attach") if matches!(script, Script::WindowsCaller(_)) => {
                            let Script::WindowsCaller(name) = script else { unreachable!() };
                            let from = (method == "exec.attach").then(|| body["params"]["from_seq"].as_u64().unwrap());
                            for record in super::windows_caller_fixture::records(name, from) {
                                replies.push(reply(FrameType::StreamData, record));
                            }
                            replies.push(Frame::build_with_version(header.ver, FrameType::StreamEnd, header.flags, header.channel, header.epoch, header.corr, vec![]).unwrap());
                        }
                        "exec.run" if matches!(script, Script::ReturnPathsUnsupported) => {
                            let terminal: Value = serde_json::from_str(include_str!("fixtures/motor/return-paths-unsupported.json")).unwrap();
                            replies.push(reply(FrameType::StreamData, terminal));
                            replies.push(Frame::build_with_version(header.ver, FrameType::StreamEnd, header.flags, header.channel, header.epoch, header.corr, vec![]).unwrap());
                        }
                        "exec.attach" if matches!(script, Script::ReturnVector(_) | Script::ReturnVectorAttach { .. }) => {
                            // Replay the vector from the requested seq, as a
                            // runner that still keeps the job's files does.
                            let name = match script {
                                Script::ReturnVector(name) | Script::ReturnVectorAttach { vector: name, .. } => name,
                                _ => unreachable!(),
                            };
                            let from = body["params"]["from_seq"].as_u64().unwrap();
                            for mut record in super::return_vector_fixture::return_vector_records(name) {
                                if let (Script::ReturnVectorAttach { terminal, .. }, StreamRecord::Terminal(record)) = (script, &mut record) {
                                    terminal(record);
                                }
                                let seq = match &record {
                                    StreamRecord::Accepted(_) => continue,
                                    StreamRecord::Started(started) => Some(started.seq),
                                    StreamRecord::Output(output) => Some(output.seq),
                                    StreamRecord::ReturnChunk(chunk) => Some(chunk.seq),
                                    StreamRecord::ReturnManifest(manifest) => Some(manifest.seq),
                                    _ => None,
                                };
                                if seq.is_none_or(|seq| seq >= from) {
                                    replies.push(reply(FrameType::StreamData, serde_json::to_value(record).unwrap()));
                                }
                            }
                            replies.push(Frame::build_with_version(header.ver, FrameType::StreamEnd, header.flags, header.channel, header.epoch, header.corr, vec![]).unwrap());
                        }
                        "exec.run" if matches!(script, Script::ReturnVector(_) | Script::ReturnVectorReporting { .. } | Script::GatedReturnVector(_) | Script::MotorExpiredReplay) => {
                            let records = match script {
                                Script::ReturnVector(name) | Script::ReturnVectorReporting { vector: name, .. } | Script::GatedReturnVector(name) => super::return_vector_fixture::return_vector_records(name),
                                _ => super::return_vector_fixture::motor_expired_replay(4, None),
                            };
                            // A replay vector starts after the records the caller
                            // already had; stand in for them with empty output.
                            let first_seq = records.iter().find_map(|record| match record {
                                StreamRecord::Started(started) => Some(started.seq),
                                StreamRecord::Output(output) => Some(output.seq),
                                StreamRecord::ReturnChunk(chunk) => Some(chunk.seq),
                                StreamRecord::ReturnManifest(manifest) => Some(manifest.seq),
                                _ => None,
                            }).unwrap_or(0);
                            let mut records = records.into_iter();
                            let mut accepted = if let Some(StreamRecord::Accepted(accepted)) = records.as_slice().first().cloned() {
                                records.next();
                                accepted
                            } else {
                                Accepted::new(id(), 1)
                            };
                            if matches!(script, Script::ReturnVectorReporting { acknowledge_windows: true, .. }) {
                                accepted = accepted.with_platform(Platform::Windows);
                            }
                            replies.push(reply(FrameType::StreamData, serde_json::to_value(StreamRecord::Accepted(accepted)).unwrap()));
                            for seq in 0..first_seq {
                                replies.push(reply(FrameType::StreamData, serde_json::to_value(StreamRecord::Output(Output::new(seq, OutputStream::Stdout, BytePayload(Vec::new())))).unwrap()));
                            }
                            for mut record in records {
                                if let Script::ReturnVectorReporting { paths, changed, .. } = script {
                                    match &mut record {
                                        StreamRecord::ReturnManifest(manifest) => {
                                            assert_eq!(manifest.files.len(), paths.len());
                                            for (file, path) in manifest.files.iter_mut().zip(paths) {
                                                file.path = (*path).into();
                                            }
                                        }
                                        StreamRecord::Terminal(terminal) => {
                                            terminal.workspace_changes = Some(changed.iter().map(|path| path.to_string()).collect());
                                        }
                                        _ => {}
                                    }
                                }
                                replies.push(reply(FrameType::StreamData, serde_json::to_value(record).unwrap()));
                            }
                            replies.push(Frame::build_with_version(header.ver, FrameType::StreamEnd, header.flags, header.channel, header.epoch, header.corr, vec![]).unwrap());
                            if matches!(script, Script::GatedReturnVector(_)) {
                                // Hold every record, acceptance included, until the test releases them.
                                let frames = std::mem::take(&mut replies);
                                let writer = writer.clone();
                                let gate = server_acceptance_gate.clone();
                                producers.push(tokio::spawn(async move {
                                    gate.notified().await;
                                    for frame in frames {
                                        let _ = subc_transport::write_frame(&mut *writer.lock().await, &frame).await;
                                    }
                                }));
                            }
                        }
                        "exec.run" if matches!(script, Script::UploadCancel(_)) => {
                            let Script::UploadCancel(delivery) = script else { unreachable!() };
                            assert_eq!(body["params"]["progress"], true);
                            let progress = Progress::new(ProgressPhase::Upload, 0, None)
                                .unwrap().with_job_id(UPLOAD_CANCEL_JOB_ID.parse().unwrap());
                            replies.push(reply(FrameType::StreamData, serde_json::to_value(StreamRecord::Progress(progress)).unwrap()));
                            // Hold the upload open without Accepted until exec.cancel.
                            let terminal = matches!(delivery, UploadCancel::LiveAndReplay)
                                .then(|| raw_reply(FrameType::StreamData, UPLOAD_CANCEL_TERMINAL.to_vec()));
                            upload_stream = Some((terminal, raw_reply(FrameType::StreamEnd, vec![])));
                        }
                        "exec.attach" if matches!(script, Script::UploadCancel(_)) => {
                            let Script::UploadCancel(delivery) = script else { unreachable!() };
                            assert!(cancelled, "proof is available only after exec.cancel");
                            assert_eq!(body["params"]["job_id"], UPLOAD_CANCEL_JOB_ID);
                            if !matches!(delivery, UploadCancel::ReceiptOnly) {
                                replies.push(raw_reply(FrameType::StreamData, UPLOAD_CANCEL_TERMINAL.to_vec()));
                            }
                            replies.push(raw_reply(FrameType::StreamEnd, vec![]));
                        }
                        "exec.run" | "exec.attach" if matches!(script, Script::CancelTerminalGap) => {
                            if body["method"] == "exec.run" {
                                let accepted = StreamRecord::Accepted(Accepted::new(id(), 1));
                                replies.push(reply(FrameType::StreamData, serde_json::to_value(accepted).unwrap()));
                            } else {
                                assert!(cancelled);
                                attaches += 1;
                                if attaches == 1 {
                                    let output = StreamRecord::Output(Output::new(1, OutputStream::Stdout, BytePayload(b"B".to_vec())));
                                    let terminal = StreamRecord::Terminal(TerminalRecord::new(id(), Outcome::OutcomeUnknown, 1, 0, 0).with_execution_ended());
                                    replies.push(reply(FrameType::StreamData, serde_json::to_value(output).unwrap()));
                                    replies.push(reply(FrameType::StreamData, serde_json::to_value(terminal).unwrap()));
                                    replies.push(reply(FrameType::StreamEnd, Value::Null));
                                } else {
                                    replies.push(reply(FrameType::Error, json!({"code":"auth", "message":"host refused caller attach"})));
                                }
                            }
                        }
                        "exec.attach" if matches!(script, Script::RestartRunning { .. }) => {
                            let Script::RestartRunning { auth_refusals, lost } = script else { unreachable!() };
                            attaches += 1;
                            if attaches <= auth_refusals {
                                replies.push(reply(FrameType::Error, json!({"code":"auth", "message":"host refused caller attach"})));
                            } else {
                                if !lost {
                                    replies.push(reply(FrameType::StreamData, serde_json::to_value(StreamRecord::Output(Output::new(1, OutputStream::Stdout, BytePayload(b"remote-restart-proof\n".to_vec())))).unwrap()));
                                }
                                replies.push(reply(FrameType::StreamData, serde_json::to_value(StreamRecord::Terminal(TerminalRecord::new(id(), if lost { Outcome::OutcomeUnknown } else { Outcome::Exit { code: 0 } }, 1, 0, 0))).unwrap()));
                                replies.push(reply(FrameType::StreamEnd, Value::Null));
                            }
                        }
                        "exec.run" | "exec.attach" if matches!(script, Script::PlacementWait { .. }) => {
                            if body["method"] == "exec.run" {
                                assert_eq!(body["params"]["progress"], true);
                                replies.push(reply(FrameType::StreamData, serde_json::to_value(StreamRecord::Progress(
                                    match script {
                                        Script::PlacementWait { job_id: true } => Progress::new(ProgressPhase::PlacementWait, 0, Some("waiting for a host with 8 free vCPUs".into())).unwrap().with_job_id(id()),
                                        _ => Progress::new(ProgressPhase::PlacementWait, 26 * 60 * 1000, Some("waiting for a host with 8 free vCPUs".into())).unwrap(),
                                    }
                                )).unwrap()));
                                let accepted = reply(FrameType::StreamData, serde_json::to_value(StreamRecord::Accepted(Accepted::new(id(), 1))).unwrap());
                                let writer = writer.clone();
                                let gate = server_acceptance_gate.clone();
                                producers.push(tokio::spawn(async move {
                                    gate.notified().await;
                                    let _ = subc_transport::write_frame(&mut *writer.lock().await, &accepted).await;
                                }));
                            } else {
                                assert_eq!(body["params"]["job_id"], id().to_string());
                                let mut terminal = TerminalRecord::new(id(), if cancelled { Outcome::Cancelled } else { Outcome::OutcomeUnknown }, 0, 0, 0);
                                terminal.ran = Some(Ran::None);
                                replies.push(reply(FrameType::StreamData, serde_json::to_value(StreamRecord::Terminal(terminal)).unwrap()));
                                replies.push(reply(FrameType::StreamEnd, Value::Null));
                            }
                        }
                         "exec.run" if matches!(script, Script::AcceptedCancelStalls | Script::AcceptedCancelStallsWithOutput | Script::AcceptedCancelWithGatedProof) => {
                             replies.push(reply(FrameType::StreamData, serde_json::to_value(StreamRecord::Accepted(Accepted::new(id(), 1))).unwrap()));
                             if matches!(script, Script::AcceptedCancelWithGatedProof) {
                                 replies.push(reply(FrameType::StreamData, serde_json::to_value(StreamRecord::Started(Started::new(0, 123, 1))).unwrap()));
                             }
                         }
                         "exec.attach" if matches!(script, Script::AcceptedCancelStalls | Script::AcceptedCancelStallsWithOutput | Script::AcceptedCancelWithGatedProof) => {
                             assert_eq!(body["params"]["job_id"], id().to_string());
                             let output = matches!(script, Script::AcceptedCancelStallsWithOutput).then(|| {
                                 reply(FrameType::StreamData, serde_json::to_value(late_cancel_output()).unwrap())
                             });
                             let started = matches!(script, Script::AcceptedCancelWithGatedProof);
                             let outcome = if started {
                                 assert!(cancelled);
                                 Outcome::Cancelled
                             } else { Outcome::Exit { code: 7 } };
                             let terminal = TerminalRecord::new(id(), outcome, u64::from(output.is_some() || started), 0, 0).with_ran(Ran::Remote);
                             let terminal = reply(FrameType::StreamData, serde_json::to_value(StreamRecord::Terminal(terminal)).unwrap());
                             let end = reply(FrameType::StreamEnd, Value::Null);
                             let writer = writer.clone();
                             let output_gate = server_output_gate.clone();
                             let gate = server_completion_gate.clone();
                             producers.push(tokio::spawn(async move {
                                 if let Some(output) = output {
                                     output_gate.notified().await;
                                     if subc_transport::write_frame(&mut *writer.lock().await, &output).await.is_err() {
                                         return;
                                     }
                                 }
                                 gate.notified().await;
                                 let mut writer = writer.lock().await;
                                 let _ = subc_transport::write_frame(&mut *writer, &terminal).await;
                                 let _ = subc_transport::write_frame(&mut *writer, &end).await;
                             }));
                         }
                         "exec.run" | "exec.attach" if matches!(script, Script::WindowsCancelCompeting { .. }) => {
                             if body["method"] == "exec.run" {
                                 let Script::WindowsCancelCompeting { start_seq } = script else { unreachable!() };
                                 let accepted = StreamRecord::Accepted(Accepted::new(id(), 1));
                                 replies.push(reply(FrameType::StreamData, serde_json::to_value(accepted).unwrap()));
                                 let started = StreamRecord::Started(Started::new(start_seq, 123, 1));
                                 competing_start = Some(reply(FrameType::StreamData, serde_json::to_value(started).unwrap()));
                             } else {
                                 assert!(cancelled);
                                 assert_eq!(body["params"]["job_id"], id().to_string());
                                 // First queue same-job evidence on the original subscription,
                                 // then queue its contradictory terminal on the attach.
                                 replies.push(competing_start.take().unwrap());
                                 let terminal = StreamRecord::Terminal(TerminalRecord::new(id(), Outcome::Cancelled, 0, 0, 0).with_ran(Ran::None));
                                 replies.push(reply(FrameType::StreamData, serde_json::to_value(terminal).unwrap()));
                             }
                         }
                         "exec.run" | "exec.attach" if matches!(script, Script::WindowsCancelTerminal(_) | Script::WindowsCancelGatedAttach(_) | Script::WindowsCancelOriginal { .. }) => {
                             if body["method"] == "exec.run" {
                                 let accepted = StreamRecord::Accepted(Accepted::new(id(), 1));
                                 replies.push(reply(FrameType::StreamData, serde_json::to_value(accepted).unwrap()));
                                 if let Script::WindowsCancelOriginal { start_seq } = script {
                                     let start = start_seq.map(|seq| reply(FrameType::StreamData, serde_json::to_value(StreamRecord::Started(Started::new(seq, 123, 1))).unwrap()));
                                     let terminal = StreamRecord::Terminal(TerminalRecord::new(id(), Outcome::Cancelled, 0, 0, 0).with_ran(Ran::None));
                                     let terminal = reply(FrameType::StreamData, serde_json::to_value(terminal).unwrap());
                                     let end = reply(FrameType::StreamEnd, Value::Null);
                                     let writer = writer.clone();
                                     let gate = placement_cancelled.clone();
                                     producers.push(tokio::spawn(async move {
                                         gate.notified().await;
                                         let mut writer = writer.lock().await;
                                         if let Some(start) = start {
                                             let _ = subc_transport::write_frame(&mut *writer, &start).await;
                                         }
                                         let _ = subc_transport::write_frame(&mut *writer, &terminal).await;
                                         let _ = subc_transport::write_frame(&mut *writer, &end).await;
                                     }));
                                 }
                             } else if let (true, Script::WindowsCancelTerminal(Some(record)) | Script::WindowsCancelGatedAttach(record)) = (cancelled, script) {
                                 assert_eq!(body["params"]["job_id"], id().to_string());
                                 let terminal = StreamRecord::Terminal(record());
                                 let terminal = reply(FrameType::StreamData, serde_json::to_value(terminal).unwrap());
                                 let end = reply(FrameType::StreamEnd, Value::Null);
                                 if matches!(script, Script::WindowsCancelGatedAttach(_)) {
                                     let writer = writer.clone();
                                     let gate = server_completion_gate.clone();
                                     producers.push(tokio::spawn(async move {
                                         gate.notified().await;
                                         let mut writer = writer.lock().await;
                                         let _ = subc_transport::write_frame(&mut *writer, &terminal).await;
                                         let _ = subc_transport::write_frame(&mut *writer, &end).await;
                                     }));
                                 } else {
                                     replies.extend([terminal, end]);
                                 }
                             }
                         }
                         "exec.run" | "exec.attach" if matches!(script, Script::PlacementCancelStalls { .. } | Script::PlacementCancelStallsWithOutput) => {
                            if body["method"] == "exec.run" {
                                let progress = Progress::new(ProgressPhase::PlacementWait, 0, None).unwrap().with_job_id(id());
                                replies.push(reply(FrameType::StreamData, serde_json::to_value(StreamRecord::Progress(progress)).unwrap()));
                            } else {
                                assert_eq!(body["params"]["job_id"], id().to_string());
                                let queued = Progress::new(ProgressPhase::QueueWait, 11, None).unwrap().with_job_id(id());
                                replies.push(reply(FrameType::StreamData, serde_json::to_value(StreamRecord::Progress(queued)).unwrap()));
                                let (outcome, ran) = if matches!(script, Script::PlacementCancelStalls { started: true }) {
                                    replies.push(reply(FrameType::StreamData, serde_json::to_value(StreamRecord::Accepted(Accepted::new(id(), 1))).unwrap()));
                                    replies.push(reply(FrameType::StreamData, serde_json::to_value(StreamRecord::Started(Started::new(0, 123, 1))).unwrap()));
                                     (Outcome::OutcomeUnknown, Ran::Remote)
                                 } else {
                                     (Outcome::Exit { code: 0 }, Ran::Remote)
                                };
                                 let output = matches!(script, Script::PlacementCancelStallsWithOutput).then(|| {
                                     reply(FrameType::StreamData, serde_json::to_value(late_cancel_output()).unwrap())
                                 });
                                 let terminal = reply(FrameType::StreamData, serde_json::to_value(StreamRecord::Terminal(TerminalRecord::new(id(), outcome, u64::from(output.is_some()), 0, 0).with_ran(ran))).unwrap());
                                 let end = reply(FrameType::StreamEnd, Value::Null);
                                 let writer = writer.clone();
                                 let output_gate = server_output_gate.clone();
                                 let gate = server_completion_gate.clone();
                                 producers.push(tokio::spawn(async move {
                                     if let Some(output) = output {
                                         output_gate.notified().await;
                                         if subc_transport::write_frame(&mut *writer.lock().await, &output).await.is_err() {
                                             return;
                                         }
                                     }
                                     gate.notified().await;
                                    let mut writer = writer.lock().await;
                                    let _ = subc_transport::write_frame(&mut *writer, &terminal).await;
                                    let _ = subc_transport::write_frame(&mut *writer, &end).await;
                                }));
                            }
                        }
                        "exec.run" | "exec.attach" if matches!(script, Script::GatedAdmissionBackstop { .. }) => {
                            let phase = if matches!(script, Script::GatedAdmissionBackstop { connect: true, .. }) {
                                ProgressPhase::Connect
                            } else {
                                ProgressPhase::PlacementWait
                            };
                            let progress = Progress::new(phase, 0, None).unwrap().with_job_id(id());
                            replies.push(reply(FrameType::StreamData, serde_json::to_value(StreamRecord::Progress(progress)).unwrap()));
                            let accepted = reply(FrameType::StreamData, serde_json::to_value(StreamRecord::Accepted(Accepted::new(id(), 1))).unwrap());
                            let started = reply(FrameType::StreamData, serde_json::to_value(StreamRecord::Started(Started::new(0, 123, 1))).unwrap());
                             let terminal = reply(FrameType::StreamData, serde_json::to_value(StreamRecord::Terminal(TerminalRecord::new(id(), Outcome::Exit { code: 0 }, 0, 0, 0).with_ran(Ran::Remote))).unwrap());
                             let cancelled_terminal = reply(FrameType::StreamData, serde_json::to_value(StreamRecord::Terminal(TerminalRecord::new(id(), Outcome::Cancelled, 0, 0, 0).with_ran(Ran::None))).unwrap());
                            let end = reply(FrameType::StreamEnd, Value::Null);
                            let writer = writer.clone();
                             let acceptance = server_acceptance_gate.clone();
                             let completion = server_completion_gate.clone();
                             let cancelled = placement_cancelled.clone();
                             producers.push(tokio::spawn(async move {
                                 tokio::select! {
                                     _ = acceptance.notified() => {},
                                     _ = cancelled.notified() => {
                                         let mut writer = writer.lock().await;
                                         let _ = subc_transport::write_frame(&mut *writer, &cancelled_terminal).await;
                                         let _ = subc_transport::write_frame(&mut *writer, &end).await;
                                         return;
                                     }
                                 }
                                {
                                    let mut writer = writer.lock().await;
                                    let _ = subc_transport::write_frame(&mut *writer, &accepted).await;
                                    let _ = subc_transport::write_frame(&mut *writer, &started).await;
                                }
                                completion.notified().await;
                                let mut writer = writer.lock().await;
                                let _ = subc_transport::write_frame(&mut *writer, &terminal).await;
                                let _ = subc_transport::write_frame(&mut *writer, &end).await;
                            }));
                        }
                        "exec.attach" if matches!(script, Script::AttachUntilCancelled) && !cancelled => {},
                        "exec.run" | "exec.attach" => {
                            let attaching = body["method"] == "exec.attach";
                            if !attaching { runs += 1; }
                            if matches!(script, Script::SubmissionFreshReplyLost) {
                                if runs == 1 {
                                    replies.push(reply(FrameType::StreamData, serde_json::to_value(StreamRecord::Terminal(TerminalRecord::new(
                                        Uuid::from_bytes([0x77;16]), Outcome::RefusedBeforeStart { reason: RefusalReason::SubmissionNeverAccepted }, 0, 0, 0,
                                    ))).unwrap()));
                                    replies.push(reply(FrameType::StreamEnd, Value::Null));
                                }
                                // Later requests may be running, but provide no admission or result.
                            } else if let Script::SubmissionGapExpired { unknown } = script {
                                let initial = !attaching && runs == 1;
                                if initial {
                                    replies.push(reply(FrameType::StreamData, serde_json::to_value(StreamRecord::Accepted(Accepted::new(id(), 1))).unwrap()));
                                    for (seq, bytes) in [(0, b"A".to_vec()), (2, b"C".to_vec())] {
                                        replies.push(reply(FrameType::StreamData, serde_json::to_value(StreamRecord::Output(Output::new(seq, OutputStream::Stdout, BytePayload(bytes)))).unwrap()));
                                    }
                                }
                                let outcome = if initial { Outcome::Exit { code: 0 } } else if unknown { Outcome::OutcomeUnknown } else { Outcome::HistoryExpired };
                                replies.push(reply(FrameType::StreamData, serde_json::to_value(StreamRecord::Terminal(TerminalRecord::new(id(), outcome, 0, 0, 0))).unwrap()));
                                replies.push(reply(FrameType::StreamEnd, Value::Null));
                            } else if attaching && matches!(script, Script::Submission { .. }) {
                                let from = body["params"]["from_seq"].as_u64().unwrap();
                                for seq in from..4 {
                                    replies.push(reply(FrameType::StreamData, serde_json::to_value(StreamRecord::Output(Output::new(seq, OutputStream::Stdout, BytePayload(format!("line-{seq}\n").into_bytes())))).unwrap()));
                                }
                                replies.push(reply(FrameType::StreamData, serde_json::to_value(StreamRecord::Terminal(TerminalRecord::new(id(), Outcome::Exit { code: 0 }, 0, 0, 0))).unwrap()));
                                replies.push(reply(FrameType::StreamEnd, Value::Null));
                            } else if matches!(script, Script::QueuedThenDraining { .. }) {
                                let request = &body["params"];
                                let first = !attaching && runs == 1;
                                let stored = attaching || submission.as_ref().is_some_and(|old| {
                                    request["submission_key"].is_string() && old["submission_key"] == request["submission_key"]
                                });
                                let refused = first || stored || unkeyed_retry;
                                let job = if first || stored { id() } else if unkeyed_retry { Uuid::from_bytes([0x77; 16]) } else { Uuid::from_bytes([0x88; 16]) };
                                if first { submission = Some(request.clone()); }
                                if !attaching {
                                    replies.push(reply(FrameType::StreamData, serde_json::to_value(StreamRecord::Accepted(Accepted::new(job, 1).with_attached(stored))).unwrap()));
                                }
                                let record = if refused {
                                    TerminalRecord::new(job, Outcome::RefusedBeforeStart { reason: RefusalReason::RunnerDraining }, 0, 100, 0)
                                        .with_ran(Ran::None)
                                        .with_refusal_detail("runner draining before queued command started")
                                } else {
                                    TerminalRecord::new(job, Outcome::Exit { code: 0 }, 1, 0, 0)
                                };
                                replies.push(reply(FrameType::StreamData, serde_json::to_value(StreamRecord::Terminal(record)).unwrap()));
                                replies.push(reply(FrameType::StreamEnd, Value::Null));
                            } else if let Script::Submission { never_accepted, mismatch, always_unknown, disconnect } = script {
                                let mut request = body["params"].clone();
                                request.as_object_mut().unwrap().remove("progress");
                                let cursor = request.as_object_mut().unwrap().remove("resume_from_seq").and_then(|v| v.as_u64());
                                let keyed = request["submission_key"].is_string();
                                let same_key = keyed && submission.as_ref().is_some_and(|old| old["submission_key"] == request["submission_key"]);
                                let refusal = same_key && (mismatch || submission.as_ref() != Some(&request) || never_accepted);
                                let unknown = runs == 1 || always_unknown;
                                if !same_key { submission = Some(request); }
                                if refusal {
                                    // Refusals have their own ID, never the existing job's ID.
                                    let mut refusal_id = [0x77; 16];
                                    refusal_id[8..].copy_from_slice(&(runs as u64).to_be_bytes());
                                    let record = TerminalRecord::new(Uuid::from_bytes(refusal_id), Outcome::RefusedBeforeStart {
                                        reason: if never_accepted { RefusalReason::SubmissionNeverAccepted } else { RefusalReason::RequestRejected }
                                    }, 0, 0, 0).with_refusal_detail(if never_accepted { "submission_never_accepted" } else { "submission_key_mismatch" });
                                    replies.push(reply(FrameType::StreamData, serde_json::to_value(StreamRecord::Terminal(record)).unwrap()));
                                } else {
                                    if !(never_accepted && unknown) {
                                        replies.push(reply(FrameType::StreamData, serde_json::to_value(StreamRecord::Accepted(Accepted::new(id(), 1).with_attached(same_key))).unwrap()));
                                        // ck-motor's keyed replay cursor is exclusive. Without a cursor
                                        // it replays the whole stream, including already delivered lines.
                                        let from = cursor.map_or(0, |seq| seq + 1);
                                        let end = if unknown { 2 } else { 4 };
                                        for seq in from..end {
                                            replies.push(reply(FrameType::StreamData, serde_json::to_value(StreamRecord::Output(Output::new(seq, OutputStream::Stdout, BytePayload(format!("line-{seq}\n").into_bytes())))).unwrap()));
                                        }
                                    }
                                    if !(disconnect && runs == 1) || never_accepted {
                                        replies.push(reply(FrameType::StreamData, serde_json::to_value(StreamRecord::Terminal(TerminalRecord::new(id(), if unknown { Outcome::OutcomeUnknown } else { Outcome::Exit { code: 0 } }, 0, 0, 0))).unwrap()));
                                    }
                                }
                                if !(disconnect && runs == 1) { replies.push(reply(FrameType::StreamEnd, Value::Null)); }
                            } else {
                            if !attaching && body["params"]["progress"] == true && claims.iter().any(|claim| claim == PROGRESS_CAPABILITY) {
                                let progress = Progress::new(ProgressPhase::Upload, 14_000, Some("plain <detail>".into())).unwrap();
                                let mut progress = serde_json::to_value(StreamRecord::Progress(progress)).unwrap();
                                if matches!(script, Script::CopiedThenGatedAcceptance) {
                                    progress["job_id"] = json!(id());
                                    progress["inputs_captured_at_ms"] = json!(1);
                                }
                                replies.push(reply(FrameType::StreamData, progress));
                            }
                            let draining = matches!(script, Script::Draining { refusals, .. } | Script::DiskFull { refusals, .. } | Script::SignerRefused { refusals, .. } if runs <= refusals)
                                || matches!(script, Script::DrainingThenSigner { signer_refusals, .. } if runs <= 1 + signer_refusals)
                                || matches!(script, Script::DrainingGatedAcceptance) && runs == 1;
                            if attaching && matches!(script, Script::AttachDisconnected) {
                                // Drop the route and listener; later attach calls and connects fail.
                                return;
                            }
                            if !attaching && matches!(script, Script::DropBeforeAccepted) {
                                // Drop the connection and listener with the run in flight.
                                return;
                            }
                            if !attaching && !draining && !matches!(script, Script::Refused | Script::GatedPreStartRefusal { .. } | Script::KnownRefused | Script::WorkspaceSetupRefused | Script::RefusedWithDetail | Script::NetworkUnsupported | Script::GatedAcceptance | Script::GatedAcceptanceThenExit | Script::CopiedThenGatedAcceptance | Script::GatedAcceptanceThenRefused | Script::GatedAdmission { .. } | Script::DrainingGatedAcceptance) {
                                let mut accepted = Accepted::new(id(), if let Script::Staged { position, .. } | Script::GatedStages { position } | Script::DetachSafeStages { position } = script { position } else { 1 });
                                if matches!(script, Script::Windows { acknowledge: true, .. }) {
                                    accepted = accepted.with_platform(Platform::Windows);
                                }
                                if body["params"]["network"] != "offline" {
                                    if matches!(script, Script::NetworkGranted | Script::NetworkLost) {
                                        accepted = accepted.with_network(Network::Outbound);
                                    } else if matches!(script, Script::NetworkUnknown) {
                                        accepted = accepted.with_network(Network::Unknown("future_network".into()));
                                    }
                                }
                                replies.push(reply(FrameType::StreamData, serde_json::to_value(StreamRecord::Accepted(accepted)).unwrap()));
                                if matches!(script, Script::PreparingHost) {
                                    let progress = Progress::new(ProgressPhase::Unknown("prepare".into()), 180_000, Some("installing packages".into())).unwrap().with_job_id(id());
                                    replies.push(reply(FrameType::StreamData, serde_json::to_value(StreamRecord::Progress(progress)).unwrap()));
                                }
                                if matches!(script, Script::Windows { .. }) {
                                    replies.push(reply(FrameType::StreamData, serde_json::to_value(StreamRecord::Started(Started::new(0, 123, 1).with_path_mapping(PathMapping::new("/", r"C:\m")))).unwrap()));
                                }
                                if matches!(script, Script::Started | Script::RestartRunning { .. }) {
                                    replies.push(reply(FrameType::StreamData, serde_json::to_value(StreamRecord::Started(Started::new(0, 123, 1))).unwrap()));
                                }
                            }
                             let outcome = if matches!(script, Script::PersistentTerminalGap | Script::TransientTerminalGap | Script::TerminalGapOnce) { Outcome::Exit { code: 7 } }
                                 else if attaching && matches!(script,Script::AttachRefused) { Outcome::RefusedBeforeStart { reason: RefusalReason::Unknown("future_refusal".into()) } }
                                else if draining { Outcome::RefusedBeforeStart { reason: if matches!(script, Script::DiskFull { .. }) { RefusalReason::RunnerDiskFull } else { RefusalReason::RunnerDraining } } }
                                 else if attaching && cancelled { Outcome::Signal { signal: 15 } }
                                else { match script {
                                    Script::Lost | Script::NetworkLost => Outcome::OutcomeUnknown,
                                    Script::NetworkUnsupported => Outcome::RefusedBeforeStart { reason: RefusalReason::NetworkUnsupported },
                                    Script::Refused => Outcome::RefusedBeforeStart { reason: RefusalReason::Unknown("future_refusal".into()) },
                                    Script::KnownRefused | Script::AcceptedThenRefused => Outcome::RefusedBeforeStart { reason: RefusalReason::Unreachable },
                                    Script::WorkspaceSetupRefused => Outcome::RefusedBeforeStart { reason: RefusalReason::WorkspaceSetupFailed },
                                    Script::RefusedWithDetail => Outcome::RefusedBeforeStart { reason: RefusalReason::RunnerDraining },
                                    Script::FutureOutcome => Outcome::Unknown { kind:"future_outcome".into() },
                                    Script::Expired => Outcome::HistoryExpired,
                                    Script::QueueWaitOwner { .. } => Outcome::RefusedBeforeStart { reason: RefusalReason::QueueWaitExceeded },
                                    Script::Windows { code: Some(code), .. } => Outcome::WindowsExit { code },
                                    Script::Windows { code: None, .. } | Script::WindowsCancelRetryAcks => Outcome::OutcomeUnknown,
                                    _ => Outcome::Exit { code: 0 },
                                }};
                            if matches!(script, Script::Cancel | Script::CancelTerminal { .. } | Script::CancelRefused | Script::Continuous | Script::GatedOutput | Script::GappedCancel | Script::Staged { .. } | Script::GatedStages { .. } | Script::PreparingHost | Script::DetachSafeStages { .. } | Script::Started | Script::RestartRunning { .. } | Script::GatedAcceptance | Script::GatedAcceptanceThenExit | Script::CopiedThenGatedAcceptance | Script::GatedAcceptanceThenRefused | Script::GatedPreStartRefusal { .. } | Script::GatedAdmission { .. } | Script::DrainingGatedAcceptance) && !attaching && !draining { /* held-open run stream */ }
                            else if attaching && matches!(script, Script::GappedAttach | Script::GappedCancel) { /* output is sent below; completion waits for the test's release */ }
                            else {
                                if matches!(script, Script::Restart) {
                                    let from = if attaching { body["params"]["from_seq"].as_u64().unwrap() } else { 0 };
                                    let end = if attaching { 4 } else { 2 };
                                    for seq in from..end {
                                        replies.push(reply(FrameType::StreamData, serde_json::to_value(StreamRecord::Output(Output::new(seq, OutputStream::Stdout, BytePayload(vec![b'A' + seq as u8])))).unwrap()));
                                    }
                                }
                                if matches!(script, Script::GatedOutput) {
                                    for seq in body["params"]["from_seq"].as_u64().unwrap()..output_sent.load(std::sync::atomic::Ordering::SeqCst) {
                                        replies.push(reply(FrameType::StreamData, serde_json::to_value(StreamRecord::Output(Output::new(seq, OutputStream::Stdout, BytePayload(b"x".to_vec())))).unwrap()));
                                    }
                                }
                                if matches!(script, Script::Utf8) {
                                    for (seq,stream,bytes) in [(0,OutputStream::Stdout,vec![0xe2]),(1,OutputStream::Stderr,vec![0xf0,0x9f]),(2,OutputStream::Stdout,vec![0x82,0xac]),(3,OutputStream::Stderr,vec![0x98,0x80])] {
                                        replies.push(reply(FrameType::StreamData,serde_json::to_value(StreamRecord::Output(Output::new(seq,stream,BytePayload(bytes)))).unwrap()));
                                    }
                                }
                                 if matches!(script,Script::RetainedGap) {
                                    let output=Output::new(3,OutputStream::Stdout,BytePayload(b"D".to_vec())).with_truncated_before_seq(3);
                                    replies.push(reply(FrameType::StreamData,serde_json::to_value(StreamRecord::Output(output)).unwrap()));
                                 }
                                 if matches!(script, Script::PersistentTerminalGap | Script::TransientTerminalGap | Script::TerminalGapOnce) && !(attaching && matches!(script, Script::TerminalGapOnce)) {

                                     let from = if attaching { body["params"]["from_seq"].as_u64().unwrap() } else { 0 };
                                     let first = if attaching && matches!(script, Script::TransientTerminalGap) { from } else { from.max(1) };
                                     for seq in (first..3).rev() {
                                         replies.push(reply(FrameType::StreamData, serde_json::to_value(StreamRecord::Output(Output::new(seq, OutputStream::Stdout, BytePayload(vec![b'A' + seq as u8])))).unwrap()));
                                     }
                                 }
                                 if !matches!(script, Script::MissingTerminal) && !(attaching && matches!(script, Script::TerminalGapOnce)) && (!matches!(script, Script::Restart | Script::AttachRefused | Script::GappedAttach | Script::AttachDisconnected) || attaching) {
                                    let mut terminal = TerminalRecord::new(id(), outcome, 1, 0, 0);
                                    if matches!(script, Script::RefusedWithDetail) {
                                        let mut value = serde_json::to_value(&terminal).unwrap();
                                        value["refusal_detail"] = json!("runner says:\nmaintenance\twindow");
                                        terminal = serde_json::from_value(value).unwrap();
                                    }
                                    if let Script::QueueWaitOwner { holder } = script {
                                        terminal.refusal_detail = Some(queue_owner_detail(holder));
                                    }
                                    if matches!(script, Script::NetworkUnsupported) {
                                        terminal.refusal_detail = Some("outbound access disabled by runner policy".into());
                                    }
                                     if draining {
                                         if matches!(script, Script::DrainingGatedAcceptance) {
                                             terminal.retry_after_ms = Some(50);
                                         }
                                        if let Script::Draining { retry_after_ms, .. } | Script::DiskFull { retry_after_ms, .. } = script {
                                            terminal.retry_after_ms = retry_after_ms;
                                            terminal.refusal_detail = Some("maintenance".into());
                                        }
                                    }
                                    if let (true, Script::SignerRefused { detail, retry_after_ms, .. }) = (draining, script) {
                                        terminal = signer_refusal(detail, retry_after_ms);
                                    }
                                    if let (true, Script::DrainingThenSigner { draining_after_ms, signer_after_ms, .. }) = (draining, script) {
                                        if runs == 1 {
                                            terminal.retry_after_ms = Some(draining_after_ms);
                                            terminal.refusal_detail = Some("maintenance".into());
                                        } else {
                                            terminal = signer_refusal("runner_sign_unavailable", Some(signer_after_ms));
                                        }
                                    }
                                    if cancelled && !matches!(script, Script::PersistentTerminalGap | Script::TransientTerminalGap | Script::TerminalGapOnce) { terminal = terminal.with_killed(Killed::Cancel); }
                                    if let (true, true, Script::CancelTerminal { terminal: record, stderr }) = (attaching, cancelled, script) {
                                        terminal = record();
                                        if !stderr.is_empty() {
                                            replies.push(reply(FrameType::StreamData, serde_json::to_value(StreamRecord::Output(Output::new(0, OutputStream::Stderr, BytePayload(stderr.as_bytes().to_vec())))).unwrap()));
                                        }
                                    }
                                    if matches!(script, Script::Deadline) { terminal = terminal.with_killed(Killed::Deadline); }
                                    if matches!(script, Script::Reported) { terminal = report_vector("all"); }
                                     if matches!(script, Script::Utf8) {
                                         terminal.pipestatus=Some(vec![3,0]);
                                         terminal.workspace_changes=Some(vec!["generated.txt".into()]);
                                     }
                                     replies.push(reply(FrameType::StreamData, serde_json::to_value(StreamRecord::Terminal(terminal)).unwrap()));
                                 }
                                 if !attaching && matches!(restart, Some(RouteRestart::AfterAccepted)) {
                                     route_closed = true;
                                     warming = true;
                                     replies.extend(motor_route_closed(route_epoch));
                                 } else {
                                     replies.push(Frame::build_with_version(header.ver, FrameType::StreamEnd, header.flags, header.channel, header.epoch, header.corr, vec![]).unwrap());
                                 }
                            }
                            }
                        },
                        "exec.cancel" if matches!(script, Script::CancelRefused | Script::GatedAdmissionBackstop { cancel: AdmissionCancel::Refuse, .. }) => replies.push(reply(FrameType::Error, json!({"code":"cancel_refused","message":"runner unavailable"}))),
                         "exec.cancel" if matches!(script, Script::UploadCancel(_)) => {
                             assert_eq!(body["params"]["job_id"], UPLOAD_CANCEL_JOB_ID);
                             cancelled = true;
                             if let Some((terminal, end)) = upload_stream.take() {
                                 replies.extend(terminal);
                                 replies.push(end);
                             }
                             let receipt = CancelReply::new(UPLOAD_CANCEL_JOB_ID.parse().unwrap());
                             replies.push(reply(FrameType::Response, serde_json::to_value(receipt).unwrap()));
                         },
                         "exec.cancel" => {
                             if matches!(script, Script::GatedAdmissionBackstop { cancel: AdmissionCancel::Confirm, .. } | Script::WindowsCancelOriginal { .. }) {
                                 placement_cancelled.notify_one();
                            }
                            cancelled = true;
                            stop.store(true,std::sync::atomic::Ordering::SeqCst);
                             if matches!(script, Script::WindowsCancelRetryAcks) {
                                 retry_cancels += 1;
                                 let job = if retry_cancels < 3 { Uuid::nil() } else { id() };
                                 let receipt = reply(FrameType::Response, serde_json::to_value(CancelReply::new(job)).unwrap());
                                 if retry_cancels < 3 {
                                     replies.push(receipt);
                                 } else {
                                     let gate = server_completion_gate.clone();
                                     let writer = writer.clone();
                                     producers.push(tokio::spawn(async move {
                                         gate.notified().await;
                                         let _ = subc_transport::write_frame(&mut *writer.lock().await, &receipt).await;
                                     }));
                                 }
                             } else if !matches!(script, Script::WindowsCancelOriginal { .. }) {
                                 replies.push(reply(FrameType::Response, serde_json::to_value(CancelReply::new(id())).unwrap()));
                             }
                        },
                        "exec.status" => replies.push(reply(FrameType::Response, serde_json::to_value(StatusReply::new(0, vec![], true, vec![], "rustc test")).unwrap())),
                        _ => panic!("unexpected caller operation {body}"),
                    }
                },
                 FrameType::Cancel if matches!(script, Script::DetachSafeStages { .. } | Script::GatedOutput | Script::PlacementWait { .. } | Script::PlacementCancelStalls { .. } | Script::PlacementCancelStallsWithOutput | Script::AcceptedCancelStalls | Script::AcceptedCancelStallsWithOutput | Script::AcceptedCancelWithGatedProof | Script::GatedAdmissionBackstop { .. } | Script::AttachUntilCancelled) => {},
                FrameType::Cancel => {cancelled = true; stop.store(true,std::sync::atomic::Ordering::SeqCst);},
                _ => {},
            }
                for response in replies {
                    subc_transport::write_frame(&mut *writer.lock().await, &response)
                        .await
                        .unwrap();
                }
                if matches!(
                    script,
                    Script::Submission {
                        disconnect: true,
                        ..
                    }
                ) && runs == 1
                    && body["method"] == "exec.run"
                {
                    break;
                }
                if let Script::GatedAdmission { refuse } = script {
                    if body["method"] == "exec.run" {
                        let writer = writer.clone();
                        let gate = server_acceptance_gate.clone();
                        let stop = stop.clone();
                        producers.push(tokio::spawn(async move {
                            gate.notified().await;
                            if stop.load(std::sync::atomic::Ordering::SeqCst) {
                                return;
                            }
                            let records = if refuse {
                                vec![StreamRecord::Terminal(TerminalRecord::new(
                                    id(),
                                    Outcome::RefusedBeforeStart {
                                        reason: RefusalReason::QueueWaitExceeded,
                                    },
                                    0,
                                    0,
                                    0,
                                ))]
                            } else {
                                vec![
                                    StreamRecord::Accepted(Accepted::new(id(), 7)),
                                    StreamRecord::Output(Output::new(
                                        0,
                                        OutputStream::Stdout,
                                        BytePayload(b"admitted\n".to_vec()),
                                    )),
                                    StreamRecord::Terminal(TerminalRecord::new(
                                        id(),
                                        Outcome::Exit { code: 0 },
                                        1,
                                        0,
                                        0,
                                    )),
                                ]
                            };
                            let mut writer = writer.lock().await;
                            for record in records {
                                let frame = Frame::build_with_version(
                                    header.ver,
                                    FrameType::StreamData,
                                    header.flags,
                                    header.channel,
                                    header.epoch,
                                    header.corr,
                                    serde_json::to_vec(&record).unwrap(),
                                )
                                .unwrap();
                                if subc_transport::write_frame(&mut *writer, &frame)
                                    .await
                                    .is_err()
                                {
                                    return;
                                }
                            }
                            let end = Frame::build_with_version(
                                header.ver,
                                FrameType::StreamEnd,
                                header.flags,
                                header.channel,
                                header.epoch,
                                header.corr,
                                vec![],
                            )
                            .unwrap();
                            let _ = subc_transport::write_frame(&mut *writer, &end).await;
                        }));
                    }
                }
                if (matches!(
                    script,
                    Script::GatedAcceptance
                        | Script::GatedAcceptanceThenExit | Script::CopiedThenGatedAcceptance
                        | Script::GatedAcceptanceThenRefused
                        | Script::GatedPreStartRefusal { .. }
                ) || matches!(script, Script::DrainingGatedAcceptance) && runs > 1)
                    && body["method"] == "exec.run"
                {
                    let writer = writer.clone();
                    let gate = server_acceptance_gate.clone();
                    producers.push(tokio::spawn(async move {
                        gate.notified().await;
                        if !matches!(script, Script::GatedPreStartRefusal { .. }) {
                            let accepted = Frame::build_with_version(
                                header.ver,
                                FrameType::StreamData,
                                header.flags,
                                header.channel,
                                header.epoch,
                                header.corr,
                                serde_json::to_vec(&StreamRecord::Accepted(Accepted::new(id(), 1)))
                                    .unwrap(),
                            )
                            .unwrap();
                            let _ =
                                subc_transport::write_frame(&mut *writer.lock().await, &accepted)
                                    .await;
                        }
                        if matches!(
                            script,
                            Script::GatedAcceptanceThenExit | Script::CopiedThenGatedAcceptance
                                | Script::GatedAcceptanceThenRefused
                                | Script::GatedPreStartRefusal { .. }
                        ) {
                            let record = |ty, body: Vec<u8>| {
                                Frame::build_with_version(
                                    header.ver,
                                    ty,
                                    header.flags,
                                    header.channel,
                                    header.epoch,
                                    header.corr,
                                    body,
                                )
                                .unwrap()
                            };
                            let outcome =
                                if let Script::GatedPreStartRefusal { reason, .. } = script {
                                    Outcome::RefusedBeforeStart {
                                        reason: RefusalReason::Unknown(reason.into()),
                                    }
                                } else if matches!(script, Script::GatedAcceptanceThenRefused) {
                                    Outcome::RefusedBeforeStart {
                                        reason: RefusalReason::Unreachable,
                                    }
                                } else {
                                    Outcome::Exit { code: 0 }
                                };
                            let mut terminal = TerminalRecord::new(id(), outcome, 1, 0, 0);
                            if let Script::GatedPreStartRefusal { detail, .. } = script {
                                terminal.refusal_detail = detail.map(str::to_owned);
                            }
                            let terminal =
                                serde_json::to_vec(&StreamRecord::Terminal(terminal)).unwrap();
                            for frame in [
                                record(FrameType::StreamData, terminal),
                                record(FrameType::StreamEnd, vec![]),
                            ] {
                                let _ =
                                    subc_transport::write_frame(&mut *writer.lock().await, &frame)
                                        .await;
                            }
                        }
                    }));
                }
                if body["method"] == "exec.attach" {
                    if matches!(script, Script::GappedAttach | Script::GappedCancel) {
                        let writer = writer.clone();
                        let gate = server_completion_gate.clone();
                        let seq = body["params"]["from_seq"].as_u64().unwrap();
                        producers.push(tokio::spawn(async move {
                            let data = |record| {
                                Frame::build_with_version(
                                    header.ver,
                                    FrameType::StreamData,
                                    header.flags,
                                    header.channel,
                                    header.epoch,
                                    header.corr,
                                    serde_json::to_vec(&record).unwrap(),
                                )
                                .unwrap()
                            };
                            let output = data(StreamRecord::Output(Output::new(
                                seq,
                                OutputStream::Stdout,
                                BytePayload(vec![b'A' + seq as u8]),
                            )));
                            if subc_transport::write_frame(&mut *writer.lock().await, &output)
                                .await
                                .is_err()
                            {
                                return;
                            }
                            gate.notified().await;
                            if matches!(script, Script::GappedCancel) || seq == 2 {
                                let outcome = if cancelled {
                                    Outcome::Signal { signal: 15 }
                                } else {
                                    Outcome::Exit { code: 0 }
                                };
                                let mut terminal = TerminalRecord::new(id(), outcome, 1, 0, 0);
                                if cancelled {
                                    terminal = terminal.with_killed(Killed::Cancel);
                                }
                                if subc_transport::write_frame(
                                    &mut *writer.lock().await,
                                    &data(StreamRecord::Terminal(terminal)),
                                )
                                .await
                                .is_err()
                                {
                                    return;
                                }
                            }
                            let end = Frame::build_with_version(
                                header.ver,
                                FrameType::StreamEnd,
                                header.flags,
                                header.channel,
                                header.epoch,
                                header.corr,
                                vec![],
                            )
                            .unwrap();
                            let _ =
                                subc_transport::write_frame(&mut *writer.lock().await, &end).await;
                        }));
                    }
                }
                if matches!(
                    script,
                    Script::Staged { .. }
                        | Script::GatedStages { .. }
                        | Script::PreparingHost
                        | Script::DetachSafeStages { .. }
                ) && body["method"] == "exec.run"
                {
                    let writer = writer.clone();
                    let output_gate = server_output_gate.clone();
                    let completion_gate = server_completion_gate.clone();
                    producers.push(tokio::spawn(async move {
                        let data = |record| {
                            Frame::build_with_version(
                                header.ver,
                                FrameType::StreamData,
                                header.flags,
                                header.channel,
                                header.epoch,
                                header.corr,
                                serde_json::to_vec(&record).unwrap(),
                            )
                            .unwrap()
                        };
                        if let Script::Staged { queue, .. } = script {
                            tokio::time::sleep(queue).await;
                        } else {
                            output_gate.notified().await;
                        }
                        let output = data(StreamRecord::Output(Output::new(
                            0,
                            OutputStream::Stdout,
                            BytePayload(b"started\n".to_vec()),
                        )));
                        if subc_transport::write_frame(&mut *writer.lock().await, &output)
                            .await
                            .is_err()
                        {
                            return;
                        }
                        if let Script::Staged { run, .. } = script {
                            tokio::time::sleep(run).await;
                        } else {
                            completion_gate.notified().await;
                        }
                        let terminal =
                            TerminalRecord::new(id(), Outcome::Exit { code: 0 }, 1, 0, 0);
                        let end = Frame::build_with_version(
                            header.ver,
                            FrameType::StreamEnd,
                            header.flags,
                            header.channel,
                            header.epoch,
                            header.corr,
                            vec![],
                        )
                        .unwrap();
                        let mut writer = writer.lock().await;
                        if subc_transport::write_frame(
                            &mut *writer,
                            &data(StreamRecord::Terminal(terminal)),
                        )
                        .await
                        .is_ok()
                        {
                            let _ = subc_transport::write_frame(&mut *writer, &end).await;
                        }
                    }));
                }
                if matches!(script, Script::Continuous | Script::GatedOutput)
                    && body["method"] == "exec.run"
                {
                    let writer = writer.clone();
                    let stop = stop.clone();
                    let one = server_output_gate.clone();
                    let burst = server_completion_gate.clone();
                    let sent = output_sent.clone();
                    producers.push(tokio::spawn(async move {
                        let mut tick = tokio::time::interval(Duration::from_millis(1));
                        while !stop.load(std::sync::atomic::Ordering::SeqCst) {
                            let records = if matches!(script, Script::GatedOutput) {
                                tokio::select! {
                                    () = one.notified() => 1,
                                    () = burst.notified() => OUTPUT_BURST,
                                }
                            } else {
                                tick.tick().await;
                                1
                            };
                            let first = sent.fetch_add(records, std::sync::atomic::Ordering::SeqCst);
                            for seq in first..first + records {
                                let record = StreamRecord::Output(Output::new(
                                    seq,
                                    OutputStream::Stdout,
                                    BytePayload(b"x".to_vec()),
                                ));
                                let frame = Frame::build_with_version(
                                    header.ver,
                                    FrameType::StreamData,
                                    header.flags,
                                    header.channel,
                                    header.epoch,
                                    header.corr,
                                    serde_json::to_vec(&record).unwrap(),
                                )
                                .unwrap();
                                if subc_transport::write_frame(&mut *writer.lock().await, &frame)
                                    .await
                                    .is_err()
                                {
                                    return;
                                }
                            }
                        }
                    }));
                }
            }
            for producer in producers {
                producer.abort();
            }
        }
    });
    let dir = tempfile::tempdir().unwrap();
    // Connection files contain authentication material, so their parent must
    // stay private even when the test runner uses a permissive umask.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    }
    let connection = dir.path().join("connection.json");
    connection_file::write_atomic(
        &connection,
        &ConnectionInfo {
            schema: SCHEMA_VERSION,
            wire_version: Some(PROTOCOL_VERSION),
            endpoints: vec![Endpoint {
                host: "127.0.0.1".into(),
                port,
            }],
            key,
            daemon_id,
            pid: std::process::id(),
            daemon_ver: FAKE_DAEMON_VERSION.into(),
        },
    )
    .unwrap();
    Daemon {
        connection,
        connections,
        log,
        acceptance_gate,
        output_gate,
        completion_gate,
        requests,
        server,
        _dir: dir,
    }
}

/// A daemon whose exec-remote provider (ck-motor) goes away mid-job, the way a
/// module restart closes its routes, and stays away until the test brings it
/// back with [`OutageDaemon::restore`]. While it is away the daemon still
/// accepts connections, but its catalog lists no provider, so a caller can
/// neither open a route nor attach. Once restored, `exec.attach` replays the
/// job's records from the requested `from_seq` and ends with its terminal.
///
/// Every frame is an `exec-remote/v1` type from the published types crate, and
/// the fake does no more than ck-motor does: attach replays from `from_seq`
/// without repeating `accepted`, and nothing else reports a job's state.
pub struct OutageDaemon {
    pub(crate) connection: std::path::PathBuf,
    pub(crate) log: Arc<Mutex<Vec<Value>>>,
    /// Connections that asked for the catalog while the provider was away.
    pub(crate) refused_connects: Arc<tokio::sync::watch::Sender<usize>>,
    /// Every authenticated connection, whether or not the provider was there.
    pub(crate) connects: Arc<tokio::sync::watch::Sender<usize>>,
    /// Catalog requests currently held by [`OutageDaemon::hold_next_connect`].
    held_connects: Arc<tokio::sync::watch::Sender<usize>>,
    hold_next: Arc<std::sync::atomic::AtomicBool>,
    release_held: Arc<tokio::sync::Notify>,
    up: Arc<std::sync::atomic::AtomicBool>,
    finish_job: Arc<tokio::sync::Notify>,
    interrupt_submission: Arc<tokio::sync::Notify>,
    server: tokio::task::JoinHandle<()>,
    _dir: tempfile::TempDir,
}

impl OutageDaemon {
    /// Bring the provider back, as when ck-motor finishes restarting.
    pub fn restore(&self) {
        self.up.store(true, std::sync::atomic::Ordering::SeqCst);
    }

    /// Complete the running job, even if no caller is attached yet.
    pub fn finish_job(&self) {
        self.finish_job.notify_one();
    }

    pub fn interrupt_submission(&self) {
        self.interrupt_submission.notify_one();
    }

    /// Hold the next connection's catalog request unanswered until
    /// [`OutageDaemon::release_held_connect`], so a test can act while the
    /// reconnecting client waits for its catalog reply. The held reply reports
    /// the provider as it is at release time.
    pub fn hold_next_connect(&self) {
        self.hold_next
            .store(true, std::sync::atomic::Ordering::SeqCst);
    }

    /// Wait until a reconnect is held by [`OutageDaemon::hold_next_connect`].
    pub async fn after_held_connect(&self) {
        let mut held = self.held_connects.subscribe();
        tokio::time::timeout(Duration::from_secs(30), held.wait_for(|n| *n >= 1))
            .await
            .expect("the caller must reconnect into the held catalog request")
            .unwrap();
    }

    /// Answer the catalog request held by [`OutageDaemon::hold_next_connect`].
    pub fn release_held_connect(&self) {
        self.release_held.notify_one();
    }

    /// Wait until at least `count` connections found the provider away.
    pub async fn after_refused_connects(&self, count: usize) {
        let mut seen = self.refused_connects.subscribe();
        tokio::time::timeout(Duration::from_secs(30), seen.wait_for(|n| *n >= count))
            .await
            .expect("the caller must keep reconnecting while the runner is away")
            .unwrap();
    }

    pub fn methods(&self, method: &str) -> Vec<Value> {
        self.log
            .lock()
            .unwrap()
            .iter()
            .filter(|body| body["method"] == method)
            .cloned()
            .collect()
    }
}

impl Drop for OutageDaemon {
    fn drop(&mut self) {
        self.server.abort();
    }
}

/// The job's records, in sequence order, as ck-motor retains them for replay.
fn outage_job_records() -> Vec<StreamRecord> {
    vec![
        StreamRecord::Started(Started::new(0, 0, 1)),
        StreamRecord::Output(Output::new(
            1,
            OutputStream::Stdout,
            BytePayload(b"A".to_vec()),
        )),
        StreamRecord::Output(Output::new(
            2,
            OutputStream::Stdout,
            BytePayload(b"B".to_vec()),
        )),
    ]
}

pub async fn outage_daemon() -> OutageDaemon {
    outage_daemon_with(true, OutageReplay::Finished, None).await
}

/// The outage daemon whose accepted job is still queued (no started or output
/// records yet) when the provider restarts.
pub async fn queued_outage_daemon() -> OutageDaemon {
    outage_daemon_with(false, OutageReplay::Finished, None).await
}

/// The only keyed recovery answers used here are published exec-remote records.
/// A never-accepted key stays refused; only a new key can admit a fresh job.
#[derive(Clone, Copy)]
pub enum SubmissionOutage {
    Accepted,
    NeverAccepted,
    Ambiguous,
    /// The provider stays available. Each repeated request opens its stream at
    /// once with a progress record that names no job, then gets the next of
    /// these answers; the last one repeats.
    Early(&'static [EarlyAnswer]),
}

/// How a resubmission's stream continues after its first progress record.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum EarlyAnswer {
    Accepted,
    NeverAccepted,
    Error,
    InvalidParams,
    /// Stay open until [`OutageDaemon::interrupt_submission`], then fail.
    Hold,
}

pub async fn preaccepted_outage_daemon(answer: SubmissionOutage) -> OutageDaemon {
    outage_daemon_with(false, OutageReplay::Finished, Some(answer)).await
}

#[derive(Clone, Copy)]
pub enum OutageReplay {
    Running,
    Queued,
    QueuedWire(&'static [u8]),
    Silent,
    Finished,
    NotFound,
    /// Answer the first attach with an Error frame and no record; later ones
    /// return the finished job.
    NotFoundOnce,
    Unknown,
    Close,
    RejectedFrame,
    RejectedFrameOnce,
}

pub async fn outage_daemon_with_replay(replay: OutageReplay) -> OutageDaemon {
    outage_daemon_with(true, replay, None).await
}

/// `started` controls whether the job has started (and printed) before the
/// provider restarts; `replay` controls what re-attaching by job id returns.
async fn outage_daemon_with(
    started: bool,
    replay: OutageReplay,
    submission_answer: Option<SubmissionOutage>,
) -> OutageDaemon {
    use std::sync::atomic::{AtomicBool, Ordering};
    use subc_transport::connection_file::{self, ConnectionInfo, Endpoint, SCHEMA_VERSION};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let key = vec![0x42; subc_transport::KEY_LEN];
    let daemon_id = [0x24; subc_transport::DAEMON_ID_LEN];
    let log = Arc::new(Mutex::new(Vec::new()));
    let refused_connects = Arc::new(tokio::sync::watch::channel(0).0);
    let connects = Arc::new(tokio::sync::watch::channel(0).0);
    let held_connects = Arc::new(tokio::sync::watch::channel(0).0);
    let hold_next = Arc::new(AtomicBool::new(false));
    let release_held = Arc::new(tokio::sync::Notify::new());
    let up = Arc::new(AtomicBool::new(true));
    let finish_job = Arc::new(tokio::sync::Notify::new());
    let interrupt_submission = Arc::new(tokio::sync::Notify::new());
    let server_interrupt_submission = interrupt_submission.clone();
    let submission = Arc::new(Mutex::new((None::<Value>, false, 0)));
    let away_listed = Arc::new(AtomicBool::new(false));
    let server_finish_job = finish_job.clone();
    let (server_log, server_refused, server_up, server_key) = (
        log.clone(),
        refused_connects.clone(),
        up.clone(),
        key.clone(),
    );
    let (server_connects, server_held, server_hold_next, server_release) = (
        connects.clone(),
        held_connects.clone(),
        hold_next.clone(),
        release_held.clone(),
    );
    let server = tokio::spawn(async move {
        let mut connections = tokio::task::JoinSet::new();
        loop {
            let Ok((mut socket, _)) = listener.accept().await else {
                return;
            };
            let (log, refused, up, key) = (
                server_log.clone(),
                server_refused.clone(),
                server_up.clone(),
                server_key.clone(),
            );
            let (connects, held, hold_next, release) = (
                server_connects.clone(),
                server_held.clone(),
                server_hold_next.clone(),
                server_release.clone(),
            );
            let finish_job = server_finish_job.clone();
            let interrupt_submission = server_interrupt_submission.clone();
            let submission = submission.clone();
            let away_listed = away_listed.clone();
            connections.spawn(async move {
                if subc_transport::authenticate_server(
                    &mut socket,
                    &key,
                    &daemon_id,
                    FAKE_DAEMON_VERSION,
                    Duration::from_secs(30),
                )
                .await
                .is_err()
                {
                    return;
                }
                connects.send_modify(|count| *count += 1);
                let (mut reader, mut writer) = tokio::io::split(socket);
                while let Ok(Some(frame)) = subc_transport::read_frame(&mut reader).await {
                    if let Some(reply) = aft_base::subc_fake::server_describe_reply(&frame) {
                        if subc_transport::write_frame(&mut writer, &reply).await.is_err() {
                            break;
                        }
                        continue;
                    }
                    let header = frame.header;

                    let body: Value = serde_json::from_slice(&frame.body).unwrap_or(Value::Null);
                    let frame_of = |ty, bytes: Vec<u8>| {
                        Frame::build_with_version(
                            header.ver,
                            ty,
                            header.flags,
                            header.channel,
                            header.epoch,
                            header.corr,
                            bytes,
                        )
                        .unwrap()
                    };
                    let reply = |ty, value: Value| frame_of(ty, serde_json::to_vec(&value).unwrap());
                    let record = |record: &StreamRecord| {
                        frame_of(FrameType::StreamData, serde_json::to_vec(record).unwrap())
                    };
                    let mut replies = Vec::new();
                    let mut drop_route = false;
                    let mut hold_submission = false;
                    match header.ty {
                        FrameType::Hello => replies.push(reply(
                            FrameType::HelloAck,
                            serde_json::to_value(ModuleHelloAckBody {
                                negotiated_ver: PROTOCOL_VERSION,
                                subc_ops: vec!["catalog.list".into()],
                                subc_capabilities: vec![],
                                storage: None,
                                machine_id: None,
                                resume_token: None,
                            })
                            .unwrap(),
                        )),
                        FrameType::Request if header.channel == 0 => match body["op"].as_str() {
                            Some("catalog.list") => {
                                if hold_next.swap(false, Ordering::SeqCst) {
                                    held.send_modify(|count| *count += 1);
                                    release.notified().await;
                                    held.send_modify(|count| *count -= 1);
                                }
                                // A provider that is restarting is absent from the catalog.
                                let listed = up.load(Ordering::SeqCst);
                                let modules = if listed {
                                    away_listed.store(false, Ordering::SeqCst);
                                    let mut claims = vec!["exec-remote/v1", "exec-remote-submission-key/v1"];
                                    if matches!(submission_answer, Some(SubmissionOutage::Early(_))) {
                                        claims.push(PROGRESS_CAPABILITY);
                                    }
                                    json!([{"module_id":"executor-picked-by-capability", "roles":[], "control_ops":[], "capabilities":{"provides":claims, "requires":[]}}])
                                } else {
                                    // The first attempt after the change asks for one
                                    // module and then for the whole list. Later ones
                                    // ask for one module only. Count each attempt once.
                                    let whole = body.get("module_id").is_none();
                                    if whole || away_listed.load(Ordering::SeqCst) {
                                        refused.send_modify(|count| *count += 1);
                                    }
                                    away_listed.fetch_or(whole, Ordering::SeqCst);
                                    json!([])
                                };
                                replies.push(reply(FrameType::Response, aft_base::subc_fake::catalog_reply(&body, 1 + u64::from(!listed), &modules)));
                            }
                            Some("route.open") => replies.push(reply(
                                FrameType::Response,
                                json!({"op":"route.open", "route_channel":40, "route_epoch":1}),
                            )),
                            // subc-client 0.40 probes server.describe before it opens a
                    // route; this fake advertises nothing beyond the old protocol.
                    Some("server.describe") => replies.push(reply(
                        FrameType::Response,
                        json!({"op":"server.describe", "protocol_ver":2, "subc_ops":[], "capabilities":[], "connected_clients":1}),
                    )),
                    _ => panic!("unexpected control request {body}"),
                        },
                        FrameType::Request => {
                            log.lock().unwrap().push(body.clone());
                            match body["method"].as_str().unwrap() {
                                "exec.run" if body["params"]["network"] == "offline" => {
                                    replies.push(record(&offline_refusal()));
                                    replies.push(frame_of(FrameType::StreamEnd, Vec::new()));
                                }
                                "exec.run" => {
                                    if let Some(answer) = submission_answer {
                                        let mut saved = submission.lock().unwrap();
                                        let request = &body["params"];
                                        assert!(request["submission_key"].is_string());
                                        if let Some(original) = &saved.0 {
                                            if request["submission_key"] == original["submission_key"] {
                                                assert_eq!(request, original, "keyed recovery must repeat the frozen request");
                                                saved.2 += 1;
                                                match answer {
                                                    SubmissionOutage::Accepted => {
                                                        // Recovery identifies the existing job. Its records
                                                        // are available only through exec.attach.
                                                        replies.push(record(&StreamRecord::Accepted(Accepted::new(id(), 1).with_attached(true))));
                                                    }
                                                    SubmissionOutage::NeverAccepted => {
                                                        replies.push(record(&StreamRecord::Terminal(TerminalRecord::new(
                                                            Uuid::from_bytes([0x77; 16]),
                                                            Outcome::RefusedBeforeStart { reason: RefusalReason::SubmissionNeverAccepted },
                                                            0, 0, 0,
                                                        ))));
                                                    }
                                                    SubmissionOutage::Ambiguous => {
                                                        replies.push(record(&StreamRecord::Terminal(TerminalRecord::new(id(), Outcome::OutcomeUnknown, 0, 0, 0))));
                                                    }
                                                    SubmissionOutage::Early(answers) => {
                                                        assert_eq!(request["progress"], true);
                                                        let next = answers[(saved.2 - 1).min(answers.len() - 1)];
                                                        let mut progress = serde_json::to_value(StreamRecord::Progress(Progress::new(ProgressPhase::PlacementWait, 0, None).unwrap())).unwrap();
                                                        if matches!(next, EarlyAnswer::NeverAccepted) {
                                                            // The refused job had copied the files.
                                                            progress["inputs_captured_at_ms"] = json!(1);
                                                        }
                                                        replies.push(reply(FrameType::StreamData, progress));
                                                        let error = |code: &str| reply(FrameType::Error, json!({"code":code, "message":"placement failed"}));
                                                        match next {
                                                            EarlyAnswer::Accepted => replies.push(record(&StreamRecord::Accepted(Accepted::new(id(), 1).with_attached(true)))),
                                                            EarlyAnswer::NeverAccepted => replies.push(record(&StreamRecord::Terminal(TerminalRecord::new(
                                                                Uuid::from_bytes([0x77; 16]),
                                                                Outcome::RefusedBeforeStart { reason: RefusalReason::SubmissionNeverAccepted },
                                                                0, 0, 0,
                                                            )))),
                                                            EarlyAnswer::Error => replies.push(error("placement_failed")),
                                                            EarlyAnswer::InvalidParams => replies.push(error("invalid_params")),
                                                            EarlyAnswer::Hold => hold_submission = true,
                                                        }
                                                    }
                                                }
                                            } else {
                                                assert!(matches!(answer, SubmissionOutage::NeverAccepted | SubmissionOutage::Early(_)));
                                                assert!(!saved.1, "a never-accepted proof permits only one fresh submission");
                                                let mut original = original.clone();
                                                original["submission_key"] = request["submission_key"].clone();
                                                assert_eq!(*request, original);
                                                saved.1 = true;
                                                replies.push(record(&StreamRecord::Accepted(Accepted::new(id(), 1))));
                                                for job_record in outage_job_records() {
                                                    replies.push(record(&job_record));
                                                }
                                                replies.push(record(&StreamRecord::Terminal(TerminalRecord::new(id(), Outcome::Exit { code: 0 }, 1, 0, 0).with_ran(Ran::Remote))));
                                            }
                                            let failed = replies.last().is_some_and(|reply| reply.header.ty == FrameType::Error);
                                            if !hold_submission && !failed {
                                                replies.push(frame_of(FrameType::StreamEnd, vec![]));
                                            }
                                        } else {
                                            saved.0 = Some(request.clone());
                                            // The request reached the executor provider, but its caller saw no
                                            // Accepted before the provider and its route went away.
                                            replies.push(reply(FrameType::Error, json!({"code":"outcome_unknown", "message":"route closed by subc"})));
                                            if !matches!(answer, SubmissionOutage::Early(_)) {
                                                up.store(false, Ordering::SeqCst);
                                                drop_route = true;
                                            }
                                        }
                                    } else {
                                    replies.push(record(&StreamRecord::Accepted(Accepted::new(
                                        id(),
                                        1,
                                    ))));
                                    if started {
                                        for job_record in &outage_job_records()[..2] {
                                            replies.push(record(job_record));
                                        }
                                    }
                                    // The provider restarts while the job is still queued or
                                    // running: its route closes, and the provider stays
                                    // unavailable until restored.
                                    replies.push(reply(FrameType::Error, json!({"code":"outcome_unknown", "message":"route closed by subc"})));
                                    up.store(false, Ordering::SeqCst);
                                    drop_route = true;
                                    }
                                }
                                "exec.attach" => {
                                    assert_eq!(body["params"]["job_id"], id().to_string());
                                    let first_attach = log.lock().unwrap().iter().filter(|request| request["method"] == "exec.attach").count() == 1;
                                    let reject_frame = matches!(replay, OutageReplay::RejectedFrame)
                                        || (matches!(replay, OutageReplay::RejectedFrameOnce) && first_attach);
                                    if matches!(replay, OutageReplay::Close) {
                                        return;
                                    }
                                    if matches!(replay, OutageReplay::Unknown) {
                                        let terminal = TerminalRecord::new(id(), Outcome::OutcomeUnknown, 0, 0, 0);
                                        replies.push(record(&StreamRecord::Terminal(terminal)));
                                        replies.push(frame_of(FrameType::StreamEnd, vec![]));
                                    } else if matches!(replay, OutageReplay::NotFound) || (matches!(replay, OutageReplay::NotFoundOnce) && first_attach) {
                                        replies.push(reply(FrameType::Error, json!({"code":"job_not_found", "message":"job not found"})));
                                    } else if reject_frame {
                                        replies.push(frame_of(FrameType::StreamData, b"not JSON".to_vec()));
                                        replies.push(frame_of(FrameType::StreamEnd, vec![]));
                                    } else if matches!(replay, OutageReplay::Queued | OutageReplay::QueuedWire(_) | OutageReplay::Silent) {
                                        // Attach need not replay Accepted. A queued job may send
                                        // only display progress, or stay quiet until it finishes.
                                        if matches!(replay, OutageReplay::Queued) {
                                            replies.push(record(&StreamRecord::Progress(
                                                Progress::new(ProgressPhase::Unknown("queue_wait".into()), 42_000, None).unwrap().with_job_id(id())
                                            )));
                                        }
                                        if let OutageReplay::QueuedWire(bytes) = replay {
                                            replies.push(frame_of(FrameType::StreamData, bytes.to_vec()));
                                        }
                                    } else {
                                        let from = body["params"]["from_seq"].as_u64().unwrap();
                                        for job_record in outage_job_records() {
                                            let seq = match &job_record {
                                                StreamRecord::Started(started) => started.seq,
                                                StreamRecord::Output(output) => output.seq,
                                                _ => unreachable!(),
                                            };
                                            if seq >= from {
                                                replies.push(record(&job_record));
                                            }
                                        }
                                        if !matches!(replay, OutageReplay::Running) {
                                            let terminal =
                                                TerminalRecord::new(id(), Outcome::Exit { code: 0 }, 1, 0, 0)
                                                    .with_ran(Ran::Remote);
                                            replies.push(record(&StreamRecord::Terminal(terminal)));
                                            replies.push(frame_of(FrameType::StreamEnd, vec![]));
                                        }
                                    }
                                }
                                "exec.cancel" => replies.push(reply(
                                    FrameType::Response,
                                    serde_json::to_value(CancelReply::new(id())).unwrap(),
                                )),
                                _ => panic!("unexpected caller operation {body}"),
                            }
                        }
                        _ => {}
                    }
                    for response in replies {
                        if subc_transport::write_frame(&mut writer, &response).await.is_err() {
                            return;
                        }
                    }
                    if hold_submission {
                        interrupt_submission.notified().await;
                        let error = reply(FrameType::Error, json!({"code":"outcome_unknown", "message":"route closed by subc"}));
                        if subc_transport::write_frame(&mut writer, &error).await.is_err() {
                            return;
                        }
                    }
                    if body["method"] == "exec.attach" && matches!(replay, OutageReplay::Running | OutageReplay::Queued | OutageReplay::QueuedWire(_) | OutageReplay::Silent) {
                        finish_job.notified().await;
                        let terminal = TerminalRecord::new(id(), Outcome::Exit { code: 0 }, 1, 0, 0)
                            .with_ran(Ran::Remote);
                        for frame in [record(&StreamRecord::Terminal(terminal)), frame_of(FrameType::StreamEnd, vec![])] {
                            if subc_transport::write_frame(&mut writer, &frame).await.is_err() {
                                return;
                            }
                        }
                    }
                    if drop_route {
                        return;
                    }
                }
            });
        }
    });
    let dir = tempfile::tempdir().unwrap();
    // Connection files contain authentication material, so their parent must
    // stay private even when the test runner uses a permissive umask.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    }
    let connection = dir.path().join("connection.json");
    connection_file::write_atomic(
        &connection,
        &ConnectionInfo {
            schema: SCHEMA_VERSION,
            wire_version: Some(PROTOCOL_VERSION),
            endpoints: vec![Endpoint {
                host: "127.0.0.1".into(),
                port,
            }],
            key,
            daemon_id,
            pid: std::process::id(),
            daemon_ver: FAKE_DAEMON_VERSION.into(),
        },
    )
    .unwrap();
    OutageDaemon {
        connection,
        log,
        refused_connects,
        connects,
        held_connects,
        hold_next,
        release_held,
        up,
        finish_job,
        interrupt_submission,
        server,
        _dir: dir,
    }
}

// Unix remote-bash tests and the test-support bridge use these accessors.
// Portable wire tests read the fields directly.
impl Daemon {
    pub fn connection(&self) -> &std::path::PathBuf {
        &self.connection
    }
    pub fn connections(&self) -> &std::sync::atomic::AtomicUsize {
        &self.connections
    }
    pub fn log(&self) -> &Arc<Mutex<Vec<(subc_protocol::EnvelopeHeader, Value)>>> {
        &self.log
    }
    pub fn acceptance_gate(&self) -> &Arc<tokio::sync::Notify> {
        &self.acceptance_gate
    }
    pub fn output_gate(&self) -> &Arc<tokio::sync::Notify> {
        &self.output_gate
    }
    pub fn completion_gate(&self) -> &Arc<tokio::sync::Notify> {
        &self.completion_gate
    }
}

// Test-only accessors for the outage fixture daemon. Only the test-support
// bridge uses them; no test in this crate calls them directly.
#[cfg(feature = "test-support")]
impl OutageDaemon {
    pub fn connection(&self) -> &std::path::PathBuf {
        &self.connection
    }
    pub fn log(&self) -> &Arc<Mutex<Vec<Value>>> {
        &self.log
    }
    pub fn refused_connects(&self) -> &Arc<tokio::sync::watch::Sender<usize>> {
        &self.refused_connects
    }
    pub fn connects(&self) -> &Arc<tokio::sync::watch::Sender<usize>> {
        &self.connects
    }
}

pub(crate) const LATE_CANCEL_OUTPUT: &str = "late-runner-output\n";

fn late_cancel_output() -> StreamRecord {
    StreamRecord::Output(Output::new(
        0,
        OutputStream::Stdout,
        BytePayload(LATE_CANCEL_OUTPUT.as_bytes().to_vec()),
    ))
}

/// Check the packaged acceptance bytes, independent of the workspace lockfile.
pub fn assert_accepted_021_vector() {
    use sha2::{Digest, Sha256};
    // These hashes come from the published Prefrontal corpus in SOURCE.md,
    // not from the local fixture or a re-encoding with the caller crate.
    let source = include_bytes!("fixtures/frames/accepted.json");
    let canonical = include_bytes!("fixtures/frames/accepted.jcs");
    let checksum = include_str!("fixtures/frames/accepted.sha256");
    for (bytes, published) in [
        (
            source.as_slice(),
            "8e8f473e8a9a1138f6a6a3490a6dbb0eb7e55110cf98561588582c4ba3f9df40",
        ),
        (
            canonical.as_slice(),
            "7ee77dd3db1fb24f5c4bf7af02ba1c8af39c9d5ecfcbb55dcf68f62954705d4c",
        ),
        (
            checksum.as_bytes(),
            "26a2ee885f7b0a9e2ad59451bd41c3768b363af9ebe0e2e9853a96fc3b6f2d43",
        ),
    ] {
        assert_eq!(format!("{:x}", Sha256::digest(bytes)), published);
    }
    assert_eq!(format!("{:x}", Sha256::digest(canonical)), checksum);
    let mut value: serde_json::Value = serde_json::from_slice(source).unwrap();
    // This vector contains only ASCII strings and small integers. Sorting its
    // object keys checks the JSON Canonicalization Scheme order independently of serde.
    value.as_object_mut().unwrap().sort_keys();
    assert_eq!(serde_json::to_vec(&value).unwrap(), canonical);
    let record: StreamRecord = serde_json::from_value(value).unwrap();
    let StreamRecord::Accepted(accepted) = record else {
        panic!("accepted vector must decode as acceptance")
    };
    assert_eq!(accepted.env_not_forwarded, Some(Vec::new()));
}
