use std::collections::{HashMap, VecDeque};
use std::io::{self, BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::str::FromStr;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread;
use std::time::{Duration, Instant, SystemTime};

use crossbeam_channel::{bounded, RecvTimeoutError, Sender};
use serde::de::DeserializeOwned;
use serde_json::{json, Value};

use super::initialize_cancellation::InitializeCancellation;
use super::writer::{InitializeWrite, LspWriter};
use crate::lsp::child_registry::LspChildRegistry;
use crate::lsp::jsonrpc::{
    Notification, Request, RequestId, Response as JsonRpcResponse, ServerMessage,
};
use crate::lsp::position::path_to_uri;
use crate::lsp::registry::{ServerKind, TeardownMode};
use crate::lsp::server_start::ConfinedLaunch;
use crate::lsp::{transport, LspError};

/// Default timeout for interactive LSP requests (hover, goto-def, references, rename).
pub(crate) const INTERACTIVE_REQUEST_TIMEOUT: Duration = Duration::from_secs(8);
/// Longer budget for one-shot handshake requests (initialize, shutdown).
pub(crate) const HANDSHAKE_REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(5);
const EXIT_POLL_INTERVAL: Duration = Duration::from_millis(25);
const BIOME_STARTUP_DRAIN_GRACE: Duration = Duration::from_millis(500);
const PROXY_DISCONNECT_GRACE: Duration = Duration::from_millis(500);
const STDERR_TAIL_LINES: usize = 64;
const STDERR_LINE_BYTES: usize = 4 * 1024;
/// How long an exit report waits for the stderr reader to hit end-of-file,
/// so the last lines a dying server printed are in the report.
const STDERR_EOF_WAIT: Duration = Duration::from_millis(250);
/// Longest stderr excerpt, in bytes, carried by a single server-exit log line.
const EXIT_LOG_STDERR_BYTES: usize = 2 * 1024;
/// Longest first-stderr-line excerpt quoted in a short failure cause.
const CAUSE_STDERR_LINE_BYTES: usize = 200;
/// Longest command line quoted in exit reports.
const COMMAND_DISPLAY_BYTES: usize = 512;

#[derive(Debug)]
pub(crate) struct RustAnalyzerCapacityExhausted {
    pub(super) cap: usize,
    pub(super) current: usize,
    pub(super) project_limited: bool,
}

impl std::fmt::Display for RustAnalyzerCapacityExhausted {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f,
            "rust_analyzer_capacity_exhausted: {} worker-policy rust-analyzer process cap={} reached (current={}); retry after another worker analyzer stops",
            if self.project_limited { "project" } else { "daemon-wide" }, self.cap, self.current)
    }
}

impl std::error::Error for RustAnalyzerCapacityExhausted {}

pub(super) struct RustAnalyzerCapacity {
    active: Mutex<usize>,
    slot_released: std::sync::Condvar,
    refusals: AtomicU64,
}

#[derive(Clone, Default)]
pub(super) struct WorkerAnalyzerRoot(Arc<AtomicUsize>);

impl WorkerAnalyzerRoot {
    pub(super) fn same_root(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

pub(super) struct WorkerAnalyzerAdmission {
    pub(super) root: WorkerAnalyzerRoot,
    pub(super) project_limit: usize,
    pub(super) process_limit: usize,
}

impl WorkerAnalyzerAdmission {
    fn exhausted(&self, active: usize) -> Option<RustAnalyzerCapacityExhausted> {
        let in_root = self.root.0.load(Ordering::Relaxed);
        if self.project_limit < self.process_limit && in_root >= self.project_limit {
            Some(RustAnalyzerCapacityExhausted {
                cap: self.project_limit,
                current: in_root,
                project_limited: true,
            })
        } else if active >= self.process_limit {
            Some(RustAnalyzerCapacityExhausted {
                cap: self.process_limit,
                current: active,
                project_limited: false,
            })
        } else {
            None
        }
    }
}

pub(super) struct RustAnalyzerPermit {
    capacity: Arc<RustAnalyzerCapacity>,
    root: WorkerAnalyzerRoot,
}

impl RustAnalyzerCapacity {
    pub(super) fn acquire(
        self: &Arc<Self>,
        admission: &WorkerAnalyzerAdmission,
    ) -> io::Result<RustAnalyzerPermit> {
        self.try_acquire(admission)
            .map_err(|error| self.refuse(error))
    }

    pub(super) fn try_acquire(
        self: &Arc<Self>,
        admission: &WorkerAnalyzerAdmission,
    ) -> Result<RustAnalyzerPermit, RustAnalyzerCapacityExhausted> {
        let mut active = self.active.lock().unwrap();
        if let Some(error) = admission.exhausted(*active) {
            return Err(error);
        }
        // The global lock keeps the process and root counts in sync. The
        // permit keeps both slots reserved until the child has stopped.
        *active += 1;
        admission.root.0.fetch_add(1, Ordering::Relaxed);
        Ok(RustAnalyzerPermit {
            capacity: Arc::clone(self),
            root: admission.root.clone(),
        })
    }

    pub(super) fn refuse(&self, error: RustAnalyzerCapacityExhausted) -> io::Error {
        self.refusals.fetch_add(1, Ordering::Relaxed);
        io::Error::new(io::ErrorKind::WouldBlock, error)
    }

    pub(super) fn exhausted(
        &self,
        admission: &WorkerAnalyzerAdmission,
    ) -> Option<RustAnalyzerCapacityExhausted> {
        admission.exhausted(*self.active.lock().unwrap())
    }

    pub(super) fn wait_for_release(&self, admission: &WorkerAnalyzerAdmission, timeout: Duration) {
        let active = self.active.lock().unwrap();
        drop(
            self.slot_released
                .wait_timeout_while(active, timeout, |active| {
                    admission.exhausted(*active).is_some()
                })
                .unwrap(),
        );
    }
}

impl Drop for RustAnalyzerPermit {
    fn drop(&mut self) {
        let mut active = self.capacity.active.lock().unwrap();
        *active -= 1;
        self.root.0.fetch_sub(1, Ordering::Relaxed);
        drop(active);
        self.capacity.slot_released.notify_all();
    }
}

pub(super) fn rust_analyzer_capacity() -> &'static Arc<RustAnalyzerCapacity> {
    static CAPACITY: OnceLock<Arc<RustAnalyzerCapacity>> = OnceLock::new();
    CAPACITY.get_or_init(|| {
        Arc::new(RustAnalyzerCapacity {
            active: Mutex::new(0),
            slot_released: std::sync::Condvar::new(),
            refusals: AtomicU64::new(0),
        })
    })
}

/// Worker rust-analyzer admission refusals since process start, not failed servers.
/// Count before spawning or switching an existing analyzer to worker policy so
/// both admission paths contribute. The process-wide counter outlives the roots
/// whose requests were refused.
#[doc(hidden)]
pub fn rust_analyzer_capacity_refusals() -> u64 {
    rust_analyzer_capacity().refusals.load(Ordering::Relaxed)
}

/// rust-analyzer starts a `cargo check` of the whole workspace each time it
/// becomes quiescent after loading the workspace; 1.98 announces it about
/// 200 ms later, but a server short of CPU has taken over a second. Until it
/// begins, the published diagnostics lack every compiler error, so callers
/// that need them wait for it. When none has begun this long after
/// quiescence, the results stay unknown (never clean) until a check runs.
const WORKSPACE_CHECK_START_DEADLINE: Duration = Duration::from_secs(10);

/// How long after the successful status reply that follows a check's END
/// callers keep reading events before the check counts as current. A
/// heuristic margin for a publish job still in flight on another Worker; see
/// the `rust_check_barrier` module.
pub(crate) const FLYCHECK_PUBLISH_SETTLE: Duration = Duration::from_millis(300);

/// How long after a `textDocument/didSave` a rust-analyzer check run is
/// expected to begin. rust-analyzer 1.98 announces the run about 150 ms after
/// the save; the margin covers a busy server. When no run has begun this long
/// after the last of [`MAX_SAVE_SENDS`] sends, callers stop waiting and report
/// the compiler results as unknown: they still describe the files before the
/// save.
const SAVE_CHECK_START_GRACE: Duration = Duration::from_secs(3);

/// A save that started no check run within this long is sent again: a
/// watched-file change reaching rust-analyzer just before or after the save
/// makes it drop the check.
const SAVE_RESEND_AFTER: Duration = Duration::from_millis(1500);

/// How many times one save is sent before AFT stops waiting for its check.
const MAX_SAVE_SENDS: u8 = 3;

/// How long after the file watcher reports a Rust source change the save
/// for it is sent (see [`LspClient::owe_rust_save`]).
const EXTERNAL_SAVE_DELAY: Duration = Duration::from_secs(1);

/// A save AFT asked rust-analyzer to check.
#[derive(Debug, Clone)]
struct RustSaveRequest {
    allow_resend: bool,
    /// The saved document.
    uri: lsp_types::Uri,
    /// Set while the save has not been sent: send it once this passes.
    due_at: Option<Instant>,
    /// When the save was last sent.
    last_sent_at: Option<Instant>,
    /// How many times it has been sent.
    sends: u8,
    /// The reader's check-begin count when the save was first sent (see
    /// `LspClient::rust_check_begins_read`); `None` until then. Only a begin
    /// read after that send is a run of the saved contents.
    begins_read_at_send: Option<u64>,
}

/// How a server asked to be told about saved documents
/// (`textDocumentSync.save` in its initialize response).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SaveNotification {
    /// Send `textDocument/didSave` without the document text.
    WithoutText,
    /// Send `textDocument/didSave` carrying the saved text.
    IncludeText,
}

/// Read `textDocumentSync.save` from an initialize response's capabilities.
/// A bare sync kind (a number) or a missing or `false` `save` means the
/// server does not want save notifications.
fn parse_save_notification(capabilities: &Value) -> Option<SaveNotification> {
    match capabilities.pointer("/textDocumentSync/save")? {
        Value::Bool(true) => Some(SaveNotification::WithoutText),
        Value::Object(options) => Some(
            if options.get("includeText").and_then(Value::as_bool) == Some(true) {
                SaveNotification::IncludeText
            } else {
                SaveNotification::WithoutText
            },
        ),
        _ => None,
    }
}

/// Whether a rust-analyzer `$/progress` notification is about a check run:
/// rust-analyzer names their token `rust-analyzer/flycheck/N` and titles them
/// with the check command (`cargo check`, `cargo clippy`).
fn is_rust_check_progress(token: &str, title: Option<&str>) -> bool {
    token.contains("flycheck")
        || title.is_some_and(|title| {
            title.starts_with("cargo check")
                || title.starts_with("cargo clippy")
                || title.contains("flycheck")
        })
}

/// Whether `$/progress` parameters announce the beginning of a check run.
fn is_rust_check_begin(params: Option<&Value>) -> bool {
    let Some(params) = params else {
        return false;
    };
    let token = match params.get("token") {
        Some(Value::String(token)) => token.clone(),
        Some(Value::Number(token)) => token.to_string(),
        _ => return false,
    };
    params.pointer("/value/kind").and_then(Value::as_str) == Some("begin")
        && is_rust_check_progress(
            &token,
            params.pointer("/value/title").and_then(Value::as_str),
        )
}

/// Which `cargo check` runs rust-analyzer will make, read from the
/// initialization options AFT starts it with. Returns `(on_save, on_load)`:
/// whether a save starts a check (`checkOnSave`, on unless set to `false`),
/// and whether a check of the whole workspace also runs each time the
/// workspace finishes loading (additionally needs `check.workspace`, on
/// unless `false`). Measured with rust-analyzer 1.98: with `checkOnSave`
/// off neither runs, and with `check.workspace` off only the on-save check
/// does. Both also need the server to accept save notifications.
pub(crate) fn rust_check_triggers(initialization_options: Option<&Value>) -> (bool, bool) {
    let disabled = |value: Option<&Value>| match value {
        Some(Value::Bool(enabled)) => !enabled,
        // Older rust-analyzer configurations spell it as an object:
        // `checkOnSave: { enable: false }`.
        Some(Value::Object(options)) => options.get("enable") == Some(&Value::Bool(false)),
        _ => false,
    };
    let on_save = !disabled(initialization_options.and_then(|options| options.get("checkOnSave")));
    let on_load = on_save
        && !disabled(
            initialization_options.and_then(|options| options.pointer("/check/workspace")),
        );
    (on_save, on_load)
}

/// Whether rust-analyzer's published diagnostics carry the compiler's
/// results for the files as they are now. See
/// [`LspClient::rust_check_state`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[doc(hidden)]
pub enum RustCheckState {
    /// No check is running or expected: the published compiler results are
    /// current.
    Current,
    /// A check is running, has just ended, or is expected to begin soon:
    /// wait for it.
    Running,
    /// A check was expected and has not begun within its deadline. The
    /// published compiler results may describe older files, so they are
    /// unknown; waiting longer is unlikely to help.
    Unreported,
}

/// rust-analyzer's own notification (not part of the LSP specification)
/// that starts a `cargo check` for a document's package or the workspace.
pub(crate) enum RustAnalyzerRunFlycheck {}

impl lsp_types::notification::Notification for RustAnalyzerRunFlycheck {
    type Params = Value;
    const METHOD: &'static str = "rust-analyzer/runFlycheck";
}

pub(super) enum RustCheckRetryTarget {
    Workspace,
    Document(lsp_types::Uri),
}

#[cfg(target_os = "linux")]
fn check_spawn_parent(parent_pid: libc::pid_t) -> io::Result<()> {
    if parent_pid == 1 {
        // This runs after fork: an errno-backed error needs no heap allocation.
        Err(io::Error::from_raw_os_error(libc::ESRCH))
    } else {
        Ok(())
    }
}

/// Spawn on a process-lifetime thread on Linux: PR_SET_PDEATHSIG observes the
/// creating thread's death, even when the rest of the parent process is alive.
/// Keep initialization outside this queue so slow handshakes do not serialize
/// other servers' starts. Registry locking still covers spawn and registration.
fn spawn_lsp_child(
    mut command: Command,
    registry: &LspChildRegistry,
    reclaim_root: Option<&Path>,
    root: &Path,
    kind: &ServerKind,
    #[cfg(windows)] biome_launcher: bool,
) -> io::Result<(Child, super::child_registry::TrackedProcess)> {
    #[cfg(not(target_os = "linux"))]
    {
        registry.spawn_tracked_child(
            &mut command,
            reclaim_root,
            Some(root),
            Some(kind),
            #[cfg(windows)]
            biome_launcher,
        )
    }
    #[cfg(target_os = "linux")]
    {
        type SpawnJob = Box<dyn FnOnce() + Send>;
        static SPAWNER: std::sync::OnceLock<io::Result<std::sync::mpsc::Sender<SpawnJob>>> =
            std::sync::OnceLock::new();
        let spawner = SPAWNER
            .get_or_init(|| {
                let (tx, rx) = std::sync::mpsc::channel::<SpawnJob>();
                thread::Builder::new()
                    .name("aft-lsp-spawn".into())
                    .spawn(move || {
                        for spawn in rx {
                            spawn();
                        }
                    })?;
                // This static sender is never dropped, retaining the spawning
                // thread until process exit, independently of any LSP manager.
                Ok(tx)
            })
            .as_ref()
            .map_err(|err| io::Error::other(format!("cannot start LSP spawn thread: {err}")))?;
        let registry = registry.clone();
        let reclaim_root = reclaim_root.map(Path::to_path_buf);
        let root = root.to_path_buf();
        let kind = kind.clone();
        let (tx, rx) = std::sync::mpsc::sync_channel(1);
        spawner
            .send(Box::new(move || {
                let result = registry.spawn_tracked_child(
                    &mut command,
                    reclaim_root.as_deref(),
                    Some(&root),
                    Some(&kind),
                );
                let _ = tx.send(result);
            }))
            .map_err(|_| io::Error::other("LSP spawn thread stopped"))?;
        rx.recv()
            .map_err(|_| io::Error::other("LSP spawn thread dropped its result"))?
    }
}

mod reopen_barrier;
mod rust_check_barrier;
mod rust_check_inputs;
use rust_check_barrier::RustCheckBarrier;
use rust_check_inputs::{RustCheckBegin, RustCheckInputFence};

enum PendingResponse {
    Request(Sender<JsonRpcResponse>, Option<u64>),
    RustCheckBarrier(Option<u64>),
    ReopenBarrier(reopen_barrier::PendingReopenBarrier),
}

type PendingMap = HashMap<RequestId, PendingResponse>;
/// Dynamic `workspace/didChangeWatchedFiles` registrations by registration
/// id. A registration whose watchers could not be parsed still counts as a
/// registration: the server asked for watched-file notifications, it just did
/// not say for which files in a form this client understands.
type WatchedFileRegistrations = Arc<Mutex<HashMap<String, Vec<RegisteredFileWatcher>>>>;

/// LSP `WatchKind` bits. A watcher that omits `kind` wants all three.
const WATCH_KIND_CREATE: u32 = 1;
const WATCH_KIND_CHANGE: u32 = 2;
const WATCH_KIND_DELETE: u32 = 4;
const WATCH_KIND_ALL: u32 = WATCH_KIND_CREATE | WATCH_KIND_CHANGE | WATCH_KIND_DELETE;

/// One file-system watcher a server registered through
/// `client/registerCapability`: the glob it wants changes for, the optional
/// base directory the glob is relative to, and which change kinds it wants.
#[derive(Debug, Clone)]
pub(crate) struct RegisteredFileWatcher {
    base: Option<PathBuf>,
    matcher: globset::GlobMatcher,
    kind: u32,
}

impl RegisteredFileWatcher {
    /// Parse one entry of `registerOptions.watchers`. Returns `None` for a
    /// shape this client does not understand, such as an invalid glob.
    fn parse(watcher: &Value) -> Option<Self> {
        let kind = watcher
            .get("kind")
            .and_then(Value::as_u64)
            .and_then(|kind| u32::try_from(kind).ok())
            .unwrap_or(WATCH_KIND_ALL);
        let glob_pattern = watcher.get("globPattern")?;
        let (base, pattern) = match glob_pattern {
            Value::String(pattern) => (None, pattern.as_str()),
            Value::Object(relative) => {
                // RelativePattern: `baseUri` is either a URI string or a
                // WorkspaceFolder object carrying one.
                let base_uri = relative.get("baseUri")?;
                let base_uri = base_uri
                    .as_str()
                    .or_else(|| base_uri.get("uri").and_then(Value::as_str))?;
                let base = url::Url::parse(base_uri).ok()?.to_file_path().ok()?;
                (Some(base), relative.get("pattern")?.as_str()?)
            }
            _ => return None,
        };
        // Globs are matched with `/` separators. Servers on Windows build
        // absolute globs from native paths, whose backslashes would otherwise
        // be read as escapes or literals that never match.
        #[cfg(windows)]
        let pattern = pattern.replace('\\', "/");
        let matcher = globset::GlobBuilder::new(pattern.as_ref())
            .literal_separator(true)
            .build()
            .ok()?
            .compile_matcher();
        Some(Self {
            base,
            matcher,
            kind,
        })
    }

    fn matches(&self, path: &Path, typ: lsp_types::FileChangeType) -> bool {
        let wanted = match typ {
            lsp_types::FileChangeType::CREATED => WATCH_KIND_CREATE,
            lsp_types::FileChangeType::DELETED => WATCH_KIND_DELETE,
            _ => WATCH_KIND_CHANGE,
        };
        if self.kind & wanted == 0 {
            return false;
        }
        match &self.base {
            Some(base) => path
                .strip_prefix(base)
                .is_ok_and(|relative| self.matcher.is_match(relative)),
            None => self.matcher.is_match(path),
        }
    }
}

/// A snapshot of every watcher a server has registered, for filtering a batch
/// of file-system events without holding the registration lock per event.
#[derive(Debug, Clone, Default)]
pub(crate) struct RegisteredFileWatchers {
    watchers: Vec<RegisteredFileWatcher>,
}

impl RegisteredFileWatchers {
    /// Whether any registered watcher wants this change to `path`.
    pub(crate) fn matches(&self, path: &Path, typ: lsp_types::FileChangeType) -> bool {
        self.watchers
            .iter()
            .any(|watcher| watcher.matches(path, typ))
    }
}

/// Lifecycle state of a language server.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ServerState {
    Starting,
    Initializing,
    Ready,
    ShuttingDown,
    Exited,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[doc(hidden)]
pub struct ServerInstanceId(u64);

impl ServerInstanceId {
    pub(crate) fn next() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        Self::allocate(&NEXT)
    }

    fn allocate(counter: &AtomicU64) -> Self {
        // Rust 1.92 predates try_update; an explicit CAS loop also avoids the
        // deprecated fetch_update API on newer toolchains.
        let mut id = counter.load(Ordering::Relaxed);
        loop {
            let next = id
                .checked_add(1)
                .expect("LSP server instance ids exhausted");
            match counter.compare_exchange_weak(id, next, Ordering::Relaxed, Ordering::Relaxed) {
                Ok(_) => return Self(id),
                Err(observed) => id = observed,
            }
        }
    }
}

/// A manager receipt identifies the server instance whose reader produced the
/// event. Managed readers always stamp it before enqueueing; startup deferral,
/// replay and runtime dispatch must preserve it so a retired reader cannot
/// mutate or signal for a replacement. Only manager-local observations and
/// synthetic test events may omit the instance; public standalone events keep
/// their payload shape and never enter the manager's channel directly.
#[derive(Debug, Clone)]
#[doc(hidden)]
pub struct ReceivedLspEvent {
    pub(crate) event: LspEvent,
    pub(crate) instance: Option<ServerInstanceId>,
    /// Stamped by the reader before enqueueing or startup deferral, on the
    /// same clock as the FIFO writer's dispatch fences.
    pub(crate) receive_order: Option<u64>,
}

impl From<LspEvent> for ReceivedLspEvent {
    fn from(event: LspEvent) -> Self {
        Self {
            event,
            instance: None,
            receive_order: None,
        }
    }
}

pub(crate) enum LspEventSender {
    Standalone(Sender<LspEvent>),
    Managed {
        sender: super::event_ingress::EventIngress,
        instance: ServerInstanceId,
    },
}

impl LspEventSender {
    fn send(&self, event: LspEvent) -> Result<(), ()> {
        self.send_ordered(event, None)
    }

    fn send_ordered(&self, event: LspEvent, receive_order: Option<u64>) -> Result<(), ()> {
        match self {
            Self::Standalone(sender) => sender.send(event).map_err(|_| ()),
            Self::Managed { sender, instance } => {
                #[cfg(all(unix, any(test, feature = "test-support")))]
                super::manager::instance_regression_tests::pause_reader(*instance);
                sender
                    .send(ReceivedLspEvent {
                        event,
                        instance: Some(*instance),
                        receive_order,
                    })
                    .map_err(|_| ())
            }
        }
    }
}

/// Events sent from background reader threads into the main loop. Manager-owned
/// readers send these payloads inside a private instance-stamped receipt.
#[derive(Debug, Clone)]
pub enum LspEvent {
    /// The reply to the `rust-analyzer/analyzerStatus` request AFT sends
    /// after a check's progress END (see the `rust_check_barrier` module).
    RustCheckBarrier {
        server_kind: ServerKind,
        root: PathBuf,
        id: RequestId,
        success: bool,
        received_at: Instant,
    },
    /// A manager-owned document pull completed; the epoch prevents a later
    /// replacement from being accepted as this pull's observation.
    DocumentDiagnosticsPulled {
        server_kind: ServerKind,
        root: PathBuf,
        file: PathBuf,
        epoch: u64,
    },
    /// Server sent a notification (e.g. publishDiagnostics).
    Notification {
        server_kind: ServerKind,
        root: PathBuf,
        method: String,
        params: Option<Value>,
    },
    /// Server sent a request (e.g. workspace/configuration).
    ServerRequest {
        server_kind: ServerKind,
        root: PathBuf,
        id: RequestId,
        method: String,
        params: Option<Value>,
    },
    /// Server process exited or the transport stream closed.
    ServerExited {
        server_kind: ServerKind,
        root: PathBuf,
        /// PID of the process whose output stream ended. The manager uses it
        /// to tell a dead server apart from a newer one for the same root.
        pid: u32,
        reason: ServerExitReason,
    },
}

impl LspEvent {
    pub(crate) fn server_key(&self) -> super::roots::ServerKey {
        let (Self::Notification {
            server_kind, root, ..
        }
        | Self::ServerRequest {
            server_kind, root, ..
        }
        | Self::ServerExited {
            server_kind, root, ..
        }
        | Self::DocumentDiagnosticsPulled {
            server_kind, root, ..
        }
        | Self::RustCheckBarrier {
            server_kind, root, ..
        }) = self;
        super::roots::ServerKey {
            kind: server_kind.clone(),
            root: root.clone(),
        }
    }
}

/// Why the background reader stopped.
///
/// A framing or I/O error on a still-running server used to be collapsed into
/// the same `ServerExited` event as a real EOF, so the manager dropped the
/// client without knowing whether the child was actually gone.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ServerExitReason {
    /// `read_message` returned `Ok(None)`: the stdout stream closed cleanly.
    Eof,
    /// `read_message` returned an I/O or framing error. The child may still be
    /// alive; the payload is the `Display` of that error so the next leak can
    /// be diagnosed from the log line.
    ReadError(String),
    /// The pending-response mutex was poisoned. The reader cannot continue.
    PendingLockPoisoned,
}

impl std::fmt::Display for ServerExitReason {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Eof => write!(f, "eof"),
            Self::ReadError(err) => write!(f, "read error: {err}"),
            Self::PendingLockPoisoned => write!(f, "pending lock poisoned"),
        }
    }
}

impl ServerExitReason {
    pub(crate) fn code(&self) -> &'static str {
        match self {
            Self::Eof => "eof",
            Self::ReadError(_) => "read_error",
            Self::PendingLockPoisoned => "pending_lock_poisoned",
        }
    }

    /// Map a terminal `read_message` result onto the reason the reader stopped.
    pub(crate) fn from_read_result(
        result: io::Result<Option<crate::lsp::jsonrpc::ServerMessage>>,
    ) -> Self {
        match result {
            Ok(None) => Self::Eof,
            Err(err) => Self::ReadError(err.to_string()),
            Ok(Some(_)) => {
                debug_assert!(false, "from_read_result called on a live message");
                Self::ReadError("unexpected live message".to_string())
            }
        }
    }
}

/// Outcome of reaping a client after the reader thread stopped.
#[derive(Debug)]
pub(crate) enum ReaderExitReap {
    AlreadyExited(std::process::ExitStatus),
    KilledWhileAlive,
}

/// The part of a language server's life it was in when it stopped.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ServerPhase {
    /// The process never started, or stopped before `initialize` was sent.
    Spawn,
    /// The `initialize` handshake was in flight.
    Initialize,
    /// The server had completed `initialize` and was serving requests.
    Running,
}

impl std::fmt::Display for ServerPhase {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Spawn => "spawn",
            Self::Initialize => "initialize",
            Self::Running => "running",
        })
    }
}

/// Everything AFT knows about why one language-server process stopped: which
/// process it was, how far it got, how it ended, and what it last printed.
#[derive(Debug, Clone)]
pub struct ServerExitReport {
    pub kind: ServerKind,
    pub root: PathBuf,
    pub pid: u32,
    pub phase: ServerPhase,
    /// How the process ended; `None` when that could not be observed.
    pub status: Option<std::process::ExitStatus>,
    /// True when AFT killed a server that was still running (its output
    /// closed, or its handshake failed), so `status` reflects AFT's kill, not
    /// the server's own exit.
    pub killed_by_aft: bool,
    /// Time from spawn until the exit was observed.
    pub elapsed: Duration,
    /// Resolved executable path plus arguments.
    pub command: String,
    /// Last lines the server wrote to stderr, newline-separated.
    pub stderr_tail: String,
}

impl ServerExitReport {
    /// Human-readable exit status: `exit 3`, `signal 15 (SIGTERM)`, or
    /// `status unavailable` when the process state could not be read.
    pub fn status_text(&self) -> String {
        let status = describe_exit_status(self.status);
        if self.killed_by_aft {
            format!("killed by aft ({status})")
        } else {
            status
        }
    }

    /// A short stderr headline. Node prints a source location and code excerpt
    /// before the exception; prefer the exception to keep its errno and path.
    pub fn first_stderr_line(&self) -> Option<String> {
        let mut lines = self
            .stderr_tail
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty());
        let first = lines.next()?;
        let headline = if first.starts_with("node:") {
            lines
                .find(|line| {
                    let name = line.split([':', ' ']).next().unwrap_or_default();
                    name.ends_with("Error") && name.chars().all(|ch| ch.is_ascii_alphabetic())
                })
                .unwrap_or(first)
        } else {
            first
        };
        Some(truncate_to_bytes(headline, CAUSE_STDERR_LINE_BYTES))
    }

    /// Compact cause for error messages, e.g.
    /// `exit 101 after 0.4 s: error: could not load workspace`.
    pub fn short_cause(&self) -> String {
        let mut cause = format!(
            "{} after {:.1} s",
            self.status_text(),
            self.elapsed.as_secs_f64()
        );
        if let Some(line) = self.first_stderr_line() {
            cause.push_str(": ");
            cause.push_str(&line);
        }
        cause
    }

    /// The single log line recording this exit. `reason` says how AFT noticed
    /// (for example `eof` when the server's stdout closed).
    pub fn log_line(&self, reason: &str) -> String {
        format!(
            "exited {:?} {} ({reason}): pid={} phase={} status={} elapsed={:.1}s command={:?} stderr_tail={}",
            self.kind,
            self.root.display(),
            self.pid,
            self.phase,
            self.status_text(),
            self.elapsed.as_secs_f64(),
            self.command,
            stderr_tail_for_log(&self.stderr_tail),
        )
    }

    pub(super) fn log_exit(&self, reason: &'static str, detail: &str) {
        tracing::info!(
            server = ?self.kind, path = %self.root.display(), reason, detail,
            pid = self.pid, state = %self.phase, status = %self.status_text(),
            elapsed_ms = self.elapsed.as_millis(), command = ?self.command,
            stderr_tail = %stderr_tail_for_log(&self.stderr_tail),
            "language server exited"
        );
    }
}

/// Describe how a process ended, naming the signal when it was killed by one.
pub fn describe_exit_status(status: Option<std::process::ExitStatus>) -> String {
    let Some(status) = status else {
        return "status unavailable".to_string();
    };
    if let Some(code) = status.code() {
        return format!("exit {code}");
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        if let Some(signal) = status.signal() {
            let mut text = match signal_name(signal) {
                Some(name) => format!("signal {signal} ({name})"),
                None => format!("signal {signal}"),
            };
            if status.core_dumped() {
                text.push_str(", core dumped");
            }
            return text;
        }
    }
    format!("status {status}")
}

#[cfg(unix)]
fn signal_name(signal: i32) -> Option<&'static str> {
    let name = match signal {
        libc::SIGHUP => "SIGHUP",
        libc::SIGINT => "SIGINT",
        libc::SIGQUIT => "SIGQUIT",
        libc::SIGILL => "SIGILL",
        libc::SIGTRAP => "SIGTRAP",
        libc::SIGABRT => "SIGABRT",
        libc::SIGBUS => "SIGBUS",
        libc::SIGFPE => "SIGFPE",
        libc::SIGKILL => "SIGKILL",
        libc::SIGUSR1 => "SIGUSR1",
        libc::SIGSEGV => "SIGSEGV",
        libc::SIGUSR2 => "SIGUSR2",
        libc::SIGPIPE => "SIGPIPE",
        libc::SIGALRM => "SIGALRM",
        libc::SIGTERM => "SIGTERM",
        libc::SIGXCPU => "SIGXCPU",
        libc::SIGXFSZ => "SIGXFSZ",
        _ => return None,
    };
    Some(name)
}

/// Keep at most `max_bytes` of `text` from its start, on a char boundary.
fn truncate_to_bytes(text: &str, max_bytes: usize) -> String {
    if text.len() <= max_bytes {
        return text.to_string();
    }
    let mut end = max_bytes;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}...", &text[..end])
}

/// Render a stderr tail as one quoted log field: lines joined by ` | `, and
/// only the last `EXIT_LOG_STDERR_BYTES` kept.
fn stderr_tail_for_log(stderr_tail: &str) -> String {
    let joined = stderr_tail
        .lines()
        .map(str::trim_end)
        .filter(|line| !line.is_empty())
        .collect::<Vec<_>>()
        .join(" | ");
    if joined.is_empty() {
        return "<empty>".to_string();
    }
    if joined.len() <= EXIT_LOG_STDERR_BYTES {
        return format!("{joined:?}");
    }
    let mut start = joined.len() - EXIT_LOG_STDERR_BYTES;
    while start < joined.len() && !joined.is_char_boundary(start) {
        start += 1;
    }
    format!("{:?}", format!("...{}", &joined[start..]))
}

/// What this server told us it can do during the LSP `initialize` handshake.
///
/// We capture this once and use it to route diagnostic requests:
/// - `pull_diagnostics` → use `textDocument/diagnostic` instead of waiting for push
/// - `workspace_diagnostics` → use `workspace/diagnostic` for directory mode
///
/// Defaults are conservative: `false` means "fall back to push semantics".
/// Workspace diagnostic `refreshSupport` is advertised by the client, not the
/// server. Initialize responses therefore cannot populate refresh support here.
#[derive(Debug, Clone, Default)]
pub struct ServerDiagnosticCapabilities {
    /// Server supports `textDocument/diagnostic` (LSP 3.17 per-file pull).
    pub pull_diagnostics: bool,
    /// Server supports `workspace/diagnostic` (LSP 3.17 workspace-wide pull).
    pub workspace_diagnostics: bool,
    /// `identifier` field from server's diagnosticProvider, if any.
    /// Used to scope previousResultId tracking when multiple servers share a file.
    pub identifier: Option<String>,
}

/// rust-analyzer analysis state saved when AFT requests a workspace reload,
/// so it can be put back if the server rejects the request. It belongs to the
/// server instance it was taken from: a replacement started at the same key
/// while the reload request was outstanding never ran that load.
#[derive(Debug)]
pub(crate) struct RustWorkspaceState {
    instance: ServerInstanceId,
    quiescent: bool,
    workspace_check_owed_since: Option<Instant>,
    failure: Option<String>,
    warning: Option<String>,
    loaded_at: SystemTime,
    check_begins_at_load: u64,
}

/// Per-server work-done runs used to certify background analysis.
#[derive(Default)]
struct WorkDoneAnalysis {
    tokens: super::analysis_progress::AnalysisTokens,
    last_transition: u64,
    observed: bool,
    opens: HashMap<PathBuf, OpenAnalysis>,
    latest_input: Option<AnalysisInput>,
    last_published_epoch: u64,
    certified_report_seen: bool,
    short_publication_seen: bool,
    // The manager records the last diagnostics-store epoch when END arrives.
    // A later publication cannot borrow authority from that earlier END.
    completed_through_epoch: Option<u64>,
}

struct OpenAnalysis {
    opened_at: Instant,
    published_epoch: Option<u64>,
    published_at: Option<Instant>,
    requires_end: bool,
}

struct AnalysisInput {
    at: Instant,
    after_epoch: u64,
    requires_end: bool,
}

impl WorkDoneAnalysis {
    // Pyright need not start progress when a whole analysis fits one batch.
    // Allow a post-input publication to settle after this no-run grace; any
    // progress announcement or BEGIN instead requires an ordered END.
    const GRACE: Duration = Duration::from_secs(2);

    fn opened(&mut self, file: PathBuf) {
        self.input();
        let requires_end = self.running();
        self.opens.insert(
            file,
            OpenAnalysis {
                opened_at: Instant::now(),
                published_epoch: None,
                published_at: None,
                requires_end,
            },
        );
    }

    fn input(&mut self) {
        self.latest_input = Some(AnalysisInput {
            at: Instant::now(),
            after_epoch: self.last_published_epoch,
            requires_end: self.running(),
        });
    }

    fn certified(&mut self, no_run: bool) {
        self.certified_report_seen = true;
        self.short_publication_seen |= no_run;
    }

    fn published(&mut self, file: &Path, epoch: u64, published_at: Option<Instant>) {
        self.last_published_epoch = self.last_published_epoch.max(epoch);
        if let Some(open) = self.opens.get_mut(file) {
            open.published_epoch = Some(epoch);
            open.published_at = published_at;
        }
    }

    fn started(&mut self) {
        self.observed = true;
        for open in self.opens.values_mut() {
            open.requires_end = true;
        }
        if let Some(input) = &mut self.latest_input {
            input.requires_end = true;
        }
    }

    fn running(&self) -> bool {
        self.tokens.running()
    }

    fn covered_by_end(&self, epoch: u64) -> bool {
        self.completed_through_epoch.is_some_and(|end| epoch <= end)
    }

    fn completed(&mut self, diagnostics_epoch: u64) {
        self.completed_through_epoch = Some(diagnostics_epoch);
        self.last_published_epoch = self.last_published_epoch.max(diagnostics_epoch);
        self.short_publication_seen = false;
        self.latest_input = None;
    }

    fn record(
        &mut self,
        token: String,
        transition: super::analysis_progress::Transition,
        diagnostics_epoch: u64,
    ) {
        if !matches!(transition, super::analysis_progress::Transition::End) {
            self.started();
        }
        if self.tokens.record(token, transition) {
            self.completed(diagnostics_epoch);
        }
    }

    fn recover(
        &mut self,
        shadow: super::analysis_progress::AnalysisProgressShadow,
        diagnostics_epoch: u64,
    ) {
        if shadow.last_transition <= self.last_transition {
            return;
        }
        let start = shadow.last_start > self.last_transition;
        let complete = shadow.last_completion > self.last_transition;
        if start && shadow.last_start < shadow.last_completion {
            self.started();
        }
        if complete {
            self.completed(diagnostics_epoch);
        }
        if start && shadow.last_start > shadow.last_completion {
            self.started();
        }
        self.tokens = shadow.tokens;
        self.last_transition = shadow.last_transition;
    }

    fn pending(&self) -> bool {
        self.running()
            || self.opens.iter().any(|(file, open)| {
                if open
                    .published_epoch
                    .is_some_and(|epoch| self.certifies(file, epoch, open.published_at))
                {
                    return false;
                }
                open.opened_at.elapsed() < Self::GRACE
                    // A late publication starts its own grace period. Do not
                    // end the wait while that report is still provisional.
                    || open.published_at.is_some_and(|at| at.elapsed() < Self::GRACE)
                    || (open.requires_end && open.published_epoch.is_some())
            })
    }

    fn authority(&self) -> &'static str {
        if self.pending() {
            "analysis_progress_pending"
        } else if self.observed {
            if self.short_publication_seen {
                "post_input_publish_no_analysis_run"
            } else {
                "work_done_progress"
            }
        } else {
            "first_publish_no_analysis_progress"
        }
    }

    fn certifies(&self, file: &Path, epoch: u64, published_at: Option<Instant>) -> bool {
        if self.running() {
            return false;
        }
        if self.covered_by_end(epoch) {
            return true;
        }
        if self.latest_input.as_ref().is_some_and(|input| {
            !input.requires_end
                && epoch > input.after_epoch
                && published_at.is_some_and(|at| at >= input.at && at.elapsed() >= Self::GRACE)
        }) && self
            .opens
            .get(file)
            .is_none_or(|open| open.published_epoch == Some(epoch))
        {
            return true;
        }
        match self.opens.get(file) {
            // Pyright can finish a small analysis batch without starting a
            // progress reporter. Only this open's own publication may settle it;
            // any announced or begun run instead requires its ordered END.
            Some(open) => {
                !open.requires_end
                    && open.published_epoch == Some(epoch)
                    && published_at
                        .is_some_and(|at| at >= open.opened_at && at.elapsed() >= Self::GRACE)
            }
            None => !self.observed,
        }
    }
}

/// What a worker's sandbox changes about one server's process.
#[derive(Default)]
pub(super) struct ServerConfinement {
    /// The ready command, when the server runs inside the sandbox.
    pub(super) launch: Option<ConfinedLaunch>,
    /// The folder whose programs AFT must not name to the server.
    pub(super) excluded: Option<PathBuf>,
}

/// The variables that AFT sets for a server of `kind`, on top of `env`.
pub(super) fn server_environment(
    kind: &ServerKind,
    env: &HashMap<String, String>,
) -> HashMap<String, String> {
    // Git status may run in server descendants such as build scripts.
    // Disable its optional index lock so killing a check cannot leave
    // a stale lock behind; per-server env entries may override it.
    let mut environment = HashMap::from([("GIT_OPTIONAL_LOCKS".to_owned(), "0".to_owned())]);
    environment.extend(env.clone());
    if kind.pyright_diagnostic_source().is_some() {
        // Pyright gives its internal checker failure no diagnostic code.
        // Its localizer reads this before the system locale, so the error
        // can be distinguished from an ordinary source diagnostic.
        environment.insert("VSCODE_NLS_CONFIG".into(), r#"{"locale":"en"}"#.into());
    }
    environment
}

/// A client connected to one language server process.
pub struct LspClient {
    pub(super) teardown: TeardownMode,
    pub(crate) instance: ServerInstanceId,
    analysis_progress: WorkDoneAnalysis,
    pub(super) sourcekit_index: super::sourcekit::IndexProgress,
    pub(crate) runtime_note: Option<String>,
    pub(crate) rust_cargo_disabled_for_worker: bool,
    kind: ServerKind,
    root: PathBuf,
    state: ServerState,
    child: Child,
    child_process: super::child_registry::TrackedProcess,
    _event_ingress: Option<super::event_ingress::EventIngressLease>,
    watched_stale: bool,
    pub(super) watched_epoch: u64,
    // Held until the child exits or Drop kills/reaps it, including failed handshakes.
    _rust_analyzer_permit: Option<RustAnalyzerPermit>,
    // Drop runs after the process group has been killed and reaped.
    pub(crate) _typescript_temp_dir: Option<super::typescript_temp::TypeScriptTempDir>,
    /// The private folders of a sandboxed server, also removed after that.
    sandbox_lease: Option<Box<dyn Send + Sync>>,
    /// Child PID captured at spawn time. Used by Drop to untrack the
    /// PID from the shared registry; we capture once rather than reading
    /// `child.id()` later because Drop ordering with the Child can race.
    child_pid: u32,
    writer: LspWriter,
    biome_startup_registration_sent: Option<Arc<AtomicBool>>,

    /// Pending request responses, keyed by request ID.
    pending: Arc<Mutex<PendingMap>>,
    reopen_barriers: Arc<reopen_barrier::ReopenBarriers>,
    /// Last outbound request or document open/change/save, not server-pushed traffic.
    last_used_at: Instant,
    diagnostic_input_generation: u64,
    /// Next request ID counter.
    next_id: AtomicI64,
    /// Diagnostic capabilities reported by the server in its initialize response.
    /// `None` until `initialize()` succeeds; conservative defaults thereafter
    /// when the server doesn't advertise diagnosticProvider.
    diagnostic_caps: Option<ServerDiagnosticCapabilities>,
    pub(super) supports_pyright_restart: bool,
    pub(super) pyright_scoped_inputs: Option<blake3::Hash>,
    pub(super) typescript_scoped_inputs: super::manager::watched_freshness::TypescriptProjectCache,
    diagnostic_registrations: Arc<Mutex<super::diagnostic_registration::DiagnosticRegistrations>>,
    allow_diagnostic_registration: Arc<AtomicBool>,
    pull_diagnostics_disabled: bool,
    /// Rust-analyzer's workspace analysis has reached quiescence. Other server
    /// kinds do not use the experimental server-status signal and start
    /// authoritative by default.
    rust_analyzer_quiescent: bool,
    /// Workspace-load or check failure reported by rust-analyzer itself.
    rust_analyzer_failure: Option<String>,
    /// Non-fatal analyzer health warning; published diagnostics remain usable.
    pub(crate) rust_analyzer_warning: Option<String>,
    /// Since when AFT has been expecting rust-analyzer to begin a `cargo
    /// check`: the workspace check it starts on becoming quiescent after
    /// loading the workspace, or one AFT asked for again with
    /// `rust-analyzer/runFlycheck` (see
    /// [`LspClient::rearm_unreported_rust_check`]). Cleared when any check
    /// begins. While set, the published diagnostics lack the compiler's
    /// errors.
    rust_workspace_check_owed_since: Option<Instant>,
    /// `$/progress` tokens of rust-analyzer check runs (`cargo check`,
    /// "flycheck") that have begun and not yet ended. Compiler errors reach
    /// the diagnostics store only when such a run finishes, so while one is
    /// running the published Rust diagnostics are missing those errors.
    rust_flycheck_running: HashMap<String, RustCheckBegin>,
    /// The server event queue overflowed, so the last check cannot prove its
    /// results. Only a new BEGIN can associate later pushes with another run.
    rust_flycheck_lost: bool,
    /// Begin ordinal of the latest completed check. A matching begin/end is
    /// evidence even when a clean compiler run publishes no diagnostic rows.
    rust_completed_check_begin: Option<u64>,
    /// A check begun before reloading the Cargo workspace cannot certify the
    /// reloaded manifests, even if its queued notification is processed later.
    rust_check_begins_at_load: u64,
    /// When the Worker reply after the latest matched check end was handled.
    rust_flycheck_finished_at: Option<Instant>,
    rust_check_barrier: Option<RustCheckBarrier>,
    /// Whether the barrier for the latest check END was already asked for a
    /// second time; see `retry_failed_rust_check_barrier`.
    rust_check_barrier_retried: bool,
    /// When the most recent rust-analyzer check run began.
    rust_flycheck_started_at: Option<Instant>,
    /// The latest save AFT asked rust-analyzer to check, until a check run
    /// begins for it. rust-analyzer re-runs `cargo check` only on a save, so
    /// while this is set the published compiler errors describe the files as
    /// they were before the save.
    rust_save: Option<RustSaveRequest>,
    /// Last successful save notification, kept after its check begins so a
    /// package check can be restarted even if the document has closed.
    rust_last_saved: Option<lsp_types::Uri>,
    /// Send boundary of the latest save, document change or `runFlycheck`.
    rust_check_input_fence: RustCheckInputFence,
    /// How many check-run begin notifications the reader thread has read from
    /// the server so far, counted as they arrive rather than when events are
    /// drained. Events wait in the channel until a caller drains them, so a
    /// begin drained after a save was sent may have been sent by the server
    /// before the save, for a run of the files before the edit; comparing
    /// this count, taken when the save is sent, with the received BEGIN's
    /// ordinal tells the two apart.
    rust_check_begins_read: Arc<AtomicU64>,
    rust_check_begin_receipts: Arc<Mutex<HashMap<u64, (u64, SystemTime)>>>,
    pub(crate) completed_rust_check: Option<super::completed_rust_check::CompletedRustCheck>,
    /// How the server asked to hear about saves (`textDocumentSync.save` in
    /// its initialize response). `None` until `initialize` succeeds, and when
    /// the server did not ask.
    save_notification: Option<SaveNotification>,
    /// Whether rust-analyzer runs `cargo check` when told of a save, and
    /// whether it checks the whole workspace each time it finishes loading
    /// it (see [`rust_check_triggers`]). Both false until `initialize`
    /// succeeds, and for other servers.
    rust_checks_on_save: bool,
    rust_checks_on_load: bool,
    /// Wall-clock time at which this server last started reading the
    /// workspace's Cargo manifests: the spawn, or the latest workspace reload
    /// AFT requested. A manifest or lockfile modified after this moment is
    /// newer than what rust-analyzer loaded, so its workspace view (including
    /// a load that failed because `Cargo.lock` was stale) is out of date.
    /// Wall-clock rather than `Instant` because it is compared with file
    /// modification times.
    workspace_loaded_at: SystemTime,
    /// Dynamic `workspace/didChangeWatchedFiles` registrations requested by
    /// the server via `client/registerCapability`. Per LSP, the client must
    /// not send watched-file notifications merely because a server mentions
    /// dynamic registration during initialize; a real registration is required.
    watched_file_registrations: WatchedFileRegistrations,
    /// Shared registry that tracks live LSP child PIDs across the process
    /// so the signal handler can SIGKILL them on SIGTERM/SIGINT before
    /// aft exits. Cloned via `Arc` — multiple clients share the same set.
    child_registry: LspChildRegistry,
    stderr_tail: Arc<Mutex<VecDeque<String>>>,
    /// Set by the stderr reader when the pipe reaches end-of-file, meaning
    /// every line the server (and its descendants) wrote is in the tail.
    stderr_closed: Arc<AtomicBool>,
    /// When the process was spawned, for the elapsed time in exit reports.
    spawned_at: Instant,
    /// Resolved executable path and arguments, for exit reports.
    command_display: String,
    /// When true, `Drop` untracks but does not kill. Tests use this so a
    /// `ServerExited` handler's kill is the only thing that can reap the child.
    #[cfg(test)]
    suppress_kill_on_drop: bool,
}

impl LspClient {
    /// Spawn a new language server process and start the background reader thread.
    ///
    /// `child_registry` is a shared handle that records this child's PID so
    /// the signal handler can SIGKILL it on SIGTERM/SIGINT. Tests that don't
    /// care about signal cleanup can pass `LspChildRegistry::new()`.
    pub fn spawn(
        kind: ServerKind,
        root: PathBuf,
        binary: &Path,
        args: &[String],
        env: &HashMap<String, String>,
        event_tx: Sender<LspEvent>,
        child_registry: LspChildRegistry,
    ) -> io::Result<Self> {
        Self::spawn_with_reclaim_root(
            kind,
            root,
            binary,
            args,
            env,
            LspEventSender::Standalone(event_tx),
            child_registry,
            None,
            false,
        )
    }

    /// Spawn a language server and associate it with a reclaim-marker root.
    pub(crate) fn spawn_with_reclaim_root(
        kind: ServerKind,
        root: PathBuf,
        binary: &Path,
        args: &[String],
        env: &HashMap<String, String>,
        event_tx: LspEventSender,
        child_registry: LspChildRegistry,
        reclaim_root: Option<&Path>,
        worker_policy: bool,
    ) -> io::Result<Self> {
        let limit = crate::config::DEFAULT_WORKER_RUST_ANALYZERS;
        let permit = (kind == ServerKind::Rust && worker_policy)
            .then(|| {
                rust_analyzer_capacity().acquire(&WorkerAnalyzerAdmission {
                    root: WorkerAnalyzerRoot::default(),
                    project_limit: limit,
                    process_limit: limit,
                })
            })
            .transpose()?;
        Self::spawn_with_worker_permit(
            kind,
            root,
            binary,
            args,
            env,
            event_tx,
            child_registry,
            reclaim_root,
            permit,
            ServerConfinement::default(),
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn spawn_with_worker_permit(
        kind: ServerKind,
        root: PathBuf,
        binary: &Path,
        args: &[String],
        env: &HashMap<String, String>,
        event_tx: LspEventSender,
        child_registry: LspChildRegistry,
        reclaim_root: Option<&Path>,
        rust_analyzer_permit: Option<RustAnalyzerPermit>,
        confinement: ServerConfinement,
    ) -> io::Result<Self> {
        let ServerConfinement {
            launch: confined,
            excluded,
        } = confinement;
        let instance = match &event_tx {
            LspEventSender::Standalone(_) => ServerInstanceId::next(),
            LspEventSender::Managed { instance, .. } => *instance,
        };
        let worker_policy = rust_analyzer_permit.is_some();
        #[cfg(windows)]
        let native_proxy =
            if kind == ServerKind::Biome && crate::windows_command::is_batch_file(binary) {
                let binary_override = env
                    .iter()
                    .filter(|(key, _)| key.eq_ignore_ascii_case("BIOME_BINARY"))
                    .last()
                    .map(|(_, value)| value.into())
                    .or_else(|| std::env::var_os("BIOME_BINARY"));
                super::biome_windows::resolve_native_proxy(
                    binary,
                    std::env::consts::ARCH,
                    binary_override.as_deref().map(Path::new),
                )
            } else {
                None
            };
        #[cfg(windows)]
        let binary = native_proxy.as_deref().unwrap_or(binary);
        #[cfg(windows)]
        let is_batch_file = crate::windows_command::is_batch_file(binary);
        #[cfg(windows)]
        let biome_launcher = kind == ServerKind::Biome && is_batch_file;
        #[cfg(windows)]
        let mut command = if is_batch_file {
            crate::windows_command::batch_command(binary, args.iter())?
        } else {
            Command::new(binary)
        };
        #[cfg(not(windows))]
        let mut command = crate::effective_path::new_command(binary);
        #[cfg(windows)]
        if !is_batch_file {
            command.args(args);
        }
        for (key, value) in &server_environment(&kind, env) {
            #[cfg(windows)]
            if is_batch_file && crate::windows_command::is_batch_internal_env(key, args.len()) {
                crate::slog_warn!(
                    "ignoring reserved batch-shim environment variable {key} for LSP server"
                );
                continue;
            }
            command.env(key, value);
        }
        // The VS Code Pyright extension invokes its restart command directly.
        // Pyright handles it even when its initialize command list is empty.
        let is_pyright_launcher = kind == ServerKind::Python
            && binary
                .file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| {
                    [
                        "pyright-langserver",
                        "pyright-langserver.cmd",
                        "pyright-langserver.exe",
                        "pyright-langserver.bat",
                    ]
                    .iter()
                    .any(|launcher| launcher.eq_ignore_ascii_case(name))
                });
        #[cfg(not(windows))]
        let mut command = command.build();
        #[cfg(not(windows))]
        command.args(args);
        // The sandbox has built the whole command, environment included.
        let sandbox_lease = confined.map(|launch| {
            command = launch.command;
            launch.lease
        });
        command
            .current_dir(&root)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            // Drain stderr on a background thread so failed shims/crashes have
            // actionable diagnostics without risking pipe-buffer deadlock.
            .stderr(Stdio::piped());

        // Put each LSP child in its own process group so we can SIGKILL the
        // whole group on shutdown. Critical for npm-wrapped servers like
        // biome (`node biome lsp-proxy` spawns `cli-darwin-arm64 biome
        // lsp-proxy` as a child); killing just the wrapper PID leaves the
        // real server orphaned to PID 1.
        #[cfg(unix)]
        unsafe {
            use std::os::unix::process::CommandExt;
            command.pre_exec(|| {
                #[cfg(target_os = "linux")]
                {
                    // SIGKILL bypasses Rust cleanup. Linux ties this signal to
                    // the spawning thread, so spawn_lsp_child uses a process-
                    // lifetime thread rather than the short-lived caller. The
                    // kernel kills the direct child when that thread dies;
                    // normal shutdown separately kills the whole process group.
                    if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL) == -1 {
                        return Err(io::Error::last_os_error());
                    }
                    check_spawn_parent(libc::getppid())?;
                }
                if libc::setsid() == -1 {
                    return Err(io::Error::last_os_error());
                }
                Ok(())
            });
        }

        let spawned_at = Instant::now();
        let workspace_loaded_at = SystemTime::now();
        let command_display = truncate_to_bytes(
            &std::iter::once(binary.display().to_string())
                .chain(args.iter().cloned())
                .collect::<Vec<_>>()
                .join(" "),
            COMMAND_DISPLAY_BYTES,
        );
        let (mut child, child_process) = spawn_lsp_child(
            command,
            &child_registry,
            reclaim_root,
            &root,
            &kind,
            #[cfg(windows)]
            biome_launcher,
        )
        .map_err(|err| {
            // A spawn error from the OS names neither the program nor the
            // directory; both are what a reader needs to fix it.
            io::Error::new(
                err.kind(),
                format!(
                    "failed to start `{command_display}` in {}: {err}",
                    root.display()
                ),
            )
        })?;
        let child_pid = child.id();

        let (stdout, stdin, stderr) =
            match (child.stdout.take(), child.stdin.take(), child.stderr.take()) {
                (Some(stdout), Some(stdin), Some(stderr)) => (stdout, stdin, stderr),
                _ => {
                    // No client will own this child, so stop it here rather
                    // than leave an untracked process behind.
                    stop_tracked_child(&child_registry, &child_process, &mut child);
                    child_registry.finish_client(&child_process);
                    return Err(io::Error::other("language server is missing a stdio pipe"));
                }
            };
        let stderr_tail = Arc::new(Mutex::new(VecDeque::with_capacity(STDERR_TAIL_LINES)));
        let stderr_closed = Arc::new(AtomicBool::new(false));
        spawn_stderr_drain_thread(stderr, Arc::clone(&stderr_tail), Arc::clone(&stderr_closed));

        let writer = match LspWriter::spawn(stdin) {
            Ok(writer) => writer,
            Err(err) => {
                stop_tracked_child(&child_registry, &child_process, &mut child);
                child_registry.finish_client(&child_process);
                return Err(err);
            }
        };
        let pending = Arc::new(Mutex::new(PendingMap::new()));
        let reopen_barriers = Arc::new(reopen_barrier::ReopenBarriers::default());
        let reader_reopen_barriers = Arc::clone(&reopen_barriers);
        let watched_file_registrations = Arc::new(Mutex::new(HashMap::new()));
        let diagnostic_registrations = Arc::new(Mutex::new(
            super::diagnostic_registration::DiagnosticRegistrations::default(),
        ));
        let allow_diagnostic_registration = Arc::new(AtomicBool::new(false));
        let reader_diagnostic_registrations = Arc::clone(&diagnostic_registrations);
        let reader_allow_diagnostic_registration = Arc::clone(&allow_diagnostic_registration);
        let reader_pending = Arc::clone(&pending);
        let reader_writer = writer.clone();
        let biome_startup_registration_sent =
            (kind == ServerKind::Biome).then(|| Arc::new(AtomicBool::new(false)));
        let reader_biome_registration = biome_startup_registration_sent.clone();
        let reader_watched_file_registrations = Arc::clone(&watched_file_registrations);
        let reader_kind = kind.clone();
        let reader_root = root.clone();
        let rust_check_begins_read = Arc::new(AtomicU64::new(0));
        let reader_check_begins = Arc::clone(&rust_check_begins_read);
        let rust_check_begin_receipts = Arc::new(Mutex::new(HashMap::new()));
        let reader_check_begin_receipts = Arc::clone(&rust_check_begin_receipts);

        let event_ingress = match &event_tx {
            LspEventSender::Managed { sender, instance } => Some(sender.register(
                *instance,
                super::roots::ServerKey {
                    kind: kind.clone(),
                    root: root.clone(),
                },
            )),
            LspEventSender::Standalone(_) => None,
        };
        thread::spawn(move || {
            let mut reader = BufReader::new(stdout);
            loop {
                match transport::read_message(&mut reader) {
                    Ok(Some(ServerMessage::Response(response))) => {
                        let receive_order = reader_writer.note_received();
                        if let Ok(pending) = reader_pending.lock().map(|mut guard| {
                            let pending = guard.remove(&response.id);
                            let marker = match &pending {
                                Some(
                                    PendingResponse::Request(_, marker)
                                    | PendingResponse::RustCheckBarrier(marker),
                                ) => *marker,
                                Some(PendingResponse::ReopenBarrier(barrier)) => {
                                    barrier.unexpired_marker(Instant::now())
                                }
                                None => None,
                            };
                            reader_reopen_barriers.note_response(marker, receive_order);
                            pending
                        }) {
                            match pending {
                                Some(PendingResponse::Request(tx, _)) => {
                                    if tx.send(response).is_err() {
                                        log::debug!("response channel closed");
                                    }
                                }
                                Some(PendingResponse::RustCheckBarrier(_)) => {
                                    let _ = event_tx.send_ordered(
                                        LspEvent::RustCheckBarrier {
                                            server_kind: reader_kind.clone(),
                                            root: reader_root.clone(),
                                            success: rust_check_barrier::is_worker_reply(&response),
                                            id: response.id,
                                            received_at: Instant::now(),
                                        },
                                        Some(receive_order),
                                    );
                                }
                                Some(PendingResponse::ReopenBarrier(_)) | None => {}
                            }
                        } else {
                            let _ = event_tx.send(LspEvent::ServerExited {
                                server_kind: reader_kind.clone(),
                                root: reader_root.clone(),
                                pid: child_pid,
                                reason: ServerExitReason::PendingLockPoisoned,
                            });
                            break;
                        }
                    }
                    Ok(Some(ServerMessage::Notification { method, params })) => {
                        let receive_order = reader_writer.note_received();
                        #[cfg(feature = "test-hooks")]
                        if reader_kind == ServerKind::Rust
                            && matches!(
                                method.as_str(),
                                "$/progress" | "textDocument/publishDiagnostics"
                            )
                        {
                            super::completed_rust_check::trace::notification_received(
                                &reader_root,
                                child_pid,
                                receive_order,
                                &method,
                                params.as_ref(),
                            );
                        }
                        if method == "$/progress" && is_rust_check_begin(params.as_ref()) {
                            let ordinal = reader_check_begins.fetch_add(1, Ordering::SeqCst) + 1;
                            if let Ok(mut receipts) = reader_check_begin_receipts.lock() {
                                receipts.insert(receive_order, (ordinal, SystemTime::now()));
                            }
                            #[cfg(feature = "test-hooks")]
                            super::completed_rust_check::trace::check_begin_read(&reader_root);
                        }
                        let _ = event_tx.send_ordered(
                            LspEvent::Notification {
                                server_kind: reader_kind.clone(),
                                root: reader_root.clone(),
                                method,
                                params,
                            },
                            Some(receive_order),
                        );
                    }
                    Ok(Some(ServerMessage::Request { id, method, params })) => {
                        let receive_order = reader_writer.note_received();
                        record_watched_file_registration(
                            &reader_watched_file_registrations,
                            &method,
                            params.as_ref(),
                        );
                        if method == "client/unregisterCapability" {
                            reader_diagnostic_registrations
                                .lock()
                                .unwrap_or_else(|p| p.into_inner())
                                .record(&method, params.as_ref());
                        }
                        // Auto-respond to server requests to prevent deadlocks.
                        // Server requests (like client/registerCapability,
                        // window/workDoneProgress/create) block the server until
                        // we respond. If we don't respond, the server won't send
                        // responses to OUR pending requests → deadlock.
                        //
                        let response = server_request_response(
                            &reader_kind,
                            &reader_root,
                            id.clone(),
                            &method,
                            params.as_ref(),
                            excluded.as_deref(),
                        );
                        if let Ok(payload) = serde_json::to_string(&response) {
                            let biome_startup_registration =
                                reader_biome_registration.as_deref().filter(|sent| {
                                    method == "client/registerCapability"
                                        && !sent.load(Ordering::Acquire)
                                });
                            let answered = if let Some(sent) = biome_startup_registration {
                                // Biome waits for this final startup reply. A
                                // queued write does not prove it preceded EOF.
                                let written = reader_writer.send_ordered(payload).is_ok();
                                sent.store(written, Ordering::Release);
                                written
                            } else {
                                reader_writer.enqueue_bounded(payload)
                            };
                            // The FIFO writer must queue registration acknowledgement
                            // before any caller can queue a diagnostic pull.
                            if answered
                                && reader_allow_diagnostic_registration.load(Ordering::SeqCst)
                                && method == "client/registerCapability"
                            {
                                reader_diagnostic_registrations
                                    .lock()
                                    .unwrap_or_else(|p| p.into_inner())
                                    .record(&method, params.as_ref());
                            }
                        }
                        // Also forward as event for any interested handlers
                        let _ = event_tx.send_ordered(
                            LspEvent::ServerRequest {
                                server_kind: reader_kind.clone(),
                                root: reader_root.clone(),
                                id,
                                method,
                                params,
                            },
                            Some(receive_order),
                        );
                    }
                    Err(error) if transport::is_message_parse_error(&error) => {
                        // The complete body was consumed, so the next frame is
                        // still readable. Null-ID parse-error replies also have
                        // no pending request to satisfy.
                        reader_writer.note_received();
                        log::warn!("ignoring invalid LSP message body: {error}");
                    }
                    terminal @ (Ok(None) | Err(_)) => {
                        if let Ok(mut guard) = reader_pending.lock() {
                            guard.clear();
                        }
                        let _ = event_tx.send(LspEvent::ServerExited {
                            server_kind: reader_kind.clone(),
                            root: reader_root.clone(),
                            pid: child_pid,
                            reason: ServerExitReason::from_read_result(terminal),
                        });
                        break;
                    }
                }
            }
        });

        let rust_analyzer_quiescent = !matches!(&kind, ServerKind::Rust);
        child_registry.mark_client_live(child_pid);
        Ok(Self {
            teardown: TeardownMode::default(),
            instance,
            _rust_analyzer_permit: rust_analyzer_permit,
            _typescript_temp_dir: None,
            sandbox_lease,
            rust_cargo_disabled_for_worker: worker_policy,
            runtime_note: None,
            kind,
            root,
            state: ServerState::Starting,
            child,
            child_process,
            _event_ingress: event_ingress,
            watched_stale: false,
            watched_epoch: 0,
            child_pid,
            writer,
            biome_startup_registration_sent,
            pending,
            reopen_barriers,
            last_used_at: Instant::now(),
            diagnostic_input_generation: 0,
            next_id: AtomicI64::new(1),
            diagnostic_caps: None,
            supports_pyright_restart: is_pyright_launcher,
            pyright_scoped_inputs: None,
            typescript_scoped_inputs: Default::default(),
            diagnostic_registrations,
            allow_diagnostic_registration,
            pull_diagnostics_disabled: false,
            rust_analyzer_quiescent,
            rust_analyzer_failure: None,
            analysis_progress: WorkDoneAnalysis::default(),
            sourcekit_index: super::sourcekit::IndexProgress::default(),
            rust_analyzer_warning: None,
            rust_workspace_check_owed_since: None,
            rust_flycheck_running: HashMap::new(),
            rust_flycheck_lost: false,
            rust_completed_check_begin: None,
            rust_check_begins_at_load: 0,
            rust_flycheck_finished_at: None,
            rust_check_barrier: None,
            rust_check_barrier_retried: false,
            rust_flycheck_started_at: None,
            rust_save: None,
            rust_last_saved: None,
            rust_check_input_fence: RustCheckInputFence::default(),
            rust_check_begins_read,
            rust_check_begin_receipts,
            completed_rust_check: None,
            save_notification: None,
            rust_checks_on_save: false,
            rust_checks_on_load: false,
            workspace_loaded_at,
            watched_file_registrations,
            child_registry,
            stderr_tail,
            stderr_closed,
            spawned_at,
            command_display,
            #[cfg(test)]
            suppress_kill_on_drop: false,
        })
    }

    pub(super) fn enable_rust_worker_policy(
        &mut self,
        admission: &WorkerAnalyzerAdmission,
    ) -> io::Result<()> {
        if self.kind == ServerKind::Rust && !self.rust_cargo_disabled_for_worker {
            // A worker can arrive after a primary session spawned the child
            // but before initialize. Count that conversion before sending the
            // worker configuration; refusal drops the still-uninitialized child.
            self._rust_analyzer_permit = Some(rust_analyzer_capacity().acquire(admission)?);
            self.rust_cargo_disabled_for_worker = true;
        }
        Ok(())
    }

    /// Send the initialize request and wait for response. Transition to Ready.
    pub fn initialize(
        &mut self,
        workspace_root: &Path,
        initialization_options: Option<serde_json::Value>,
    ) -> Result<lsp_types::InitializeResult, LspError> {
        self.initialize_with_timeout(
            workspace_root,
            initialization_options,
            HANDSHAKE_REQUEST_TIMEOUT,
        )
    }

    /// Initialize within a caller-owned deadline rather than extending it with
    /// the normal standalone handshake budget.
    pub(crate) fn initialize_with_timeout(
        &mut self,
        workspace_root: &Path,
        initialization_options: Option<serde_json::Value>,
        timeout: Duration,
    ) -> Result<lsp_types::InitializeResult, LspError> {
        self.initialize_with_cancellation(workspace_root, initialization_options, timeout, None)
    }

    pub(super) fn initialize_with_cancellation(
        &mut self,
        workspace_root: &Path,
        initialization_options: Option<serde_json::Value>,
        timeout: Duration,
        startup: Option<&Arc<InitializeCancellation>>,
    ) -> Result<lsp_types::InitializeResult, LspError> {
        self.ensure_can_send()?;
        self.state = ServerState::Initializing;
        // The request write, reply and initialized notification share one
        // handshake budget, even if the server is slow to start reading stdin.
        let deadline = Instant::now() + timeout.min(HANDSHAKE_REQUEST_TIMEOUT);
        let write_budget = InitializeWrite {
            deadline,
            cancellation: startup.cloned(),
        };

        let root_url = path_to_uri(workspace_root)?;
        let root_uri = lsp_types::Uri::from_str(root_url.as_str()).map_err(|_| {
            LspError::NotFound(format!(
                "failed to convert workspace root '{}' to file URI",
                workspace_root.display()
            ))
        })?;

        // Node servers watch this process and end themselves once they can't
        // signal it. On Linux the sandbox refuses that signal although AFT
        // runs. Such a server ends when its input closes.
        let watched_process =
            (!cfg!(target_os = "linux") || self.sandbox_lease.is_none()).then(std::process::id);
        let mut params_value = json!({
            "processId": watched_process,
            "rootUri": root_uri,
            "capabilities": {
                "experimental": {
                    "serverStatusNotification": true
                },
                "workspace": {
                    "workspaceFolders": true,
                    "configuration": true,
                    "didChangeWatchedFiles": {
                        "dynamicRegistration": true
                    },
                    // LSP 3.17 workspace diagnostic pull. We declare refreshSupport=false
                    // because we drive diagnostics on-demand via pull/push and re-query
                    // when the agent calls lsp_diagnostics again — we don't need the
                    // server to proactively push refresh notifications.
                    "diagnostic": {
                        "refreshSupport": false
                    }
                },
                "textDocument": {
                    "synchronization": {
                        "dynamicRegistration": false,
                        "didSave": true,
                        "willSave": false,
                        "willSaveWaitUntil": false
                    },
                    "publishDiagnostics": {
                        "relatedInformation": true,
                        "versionSupport": true,
                        "codeDescriptionSupport": true,
                        "dataSupport": true
                    },
                    // Static discovery is the default for document diagnostics.
                    // Python dynamic registration is enabled below unless opted out.
                    // Related-document support permits cascading diagnostics for
                    // files discovered while analyzing the requested one.
                    "diagnostic": {
                        "dynamicRegistration": false,
                        "relatedDocumentSupport": true
                    }
                }
            },
            "clientInfo": {
                "name": "aft",
                "version": env!("CARGO_PKG_VERSION")
            },
            "workspaceFolders": [
                {
                    "uri": root_uri,
                    "name": workspace_root
                        .file_name()
                        .and_then(|name| name.to_str())
                        .unwrap_or("workspace")
                }
            ]
        });
        let (checks_on_save, checks_on_load) = rust_check_triggers(initialization_options.as_ref());
        self.pull_diagnostics_disabled = self.uses_analysis_progress()
            && initialization_options
                .as_ref()
                .and_then(|options| options.get("disablePullDiagnostics"))
                .and_then(Value::as_bool)
                == Some(true);
        let dynamic_diagnostics = self.uses_analysis_progress() && !self.pull_diagnostics_disabled;
        self.allow_diagnostic_registration
            .store(dynamic_diagnostics, Ordering::SeqCst);
        params_value["capabilities"]["textDocument"]["diagnostic"]["dynamicRegistration"] =
            json!(dynamic_diagnostics);
        params_value["capabilities"]["workspace"]["diagnostic"]["refreshSupport"] =
            json!(dynamic_diagnostics);
        if let Some(initialization_options) = initialization_options {
            params_value["initializationOptions"] = initialization_options;
        }
        if self.kind == ServerKind::Rust
            || super::analysis_progress::tracks_work_done_progress(&self.kind)
        {
            // Inspect uses server-initiated progress to tell when compiler
            // checks, background analysis or SourceKit indexing have finished.
            params_value["capabilities"]["window"] = json!({ "workDoneProgress": true });
        }

        let params = serde_json::from_value::<lsp_types::InitializeParams>(params_value)?;

        let request = self.start_request_value_with_budget(
            <lsp_types::request::Initialize as lsp_types::request::Request>::METHOD,
            params,
            Some(write_budget.clone()),
        )?;
        let result_value = request.wait_until(
            deadline,
            startup.map(Arc::as_ref),
            TimeoutLiveness::CheckSilence,
        )?;
        let result: lsp_types::InitializeResult = serde_json::from_value(result_value.clone())?;

        // Capture diagnostic capabilities from the initialize response. We parse
        // from a re-serialized JSON Value because the lsp-types crate's
        // diagnostic_provider strict variants reject some shapes real servers
        // emit (e.g. bare `true`), and we want defensive Default fallback.
        let caps_value = result_value
            .get("capabilities")
            .cloned()
            .unwrap_or_else(|| serde_json::to_value(&result.capabilities).unwrap_or(Value::Null));
        self.diagnostic_caps = Some(parse_diagnostic_capabilities(&caps_value));
        self.supports_pyright_restart |= result
            .capabilities
            .execute_command_provider
            .as_ref()
            .is_some_and(|provider| {
                provider
                    .commands
                    .iter()
                    .any(|command| command == super::manager::watched_freshness::RESTART_PYRIGHT)
            });
        self.save_notification = parse_save_notification(&caps_value);
        // rust-analyzer checks on save only when it hears of saves. Another
        // server run for Rust that does not ask for them runs no checks AFT
        // could wait for.
        let checks = matches!(&self.kind, ServerKind::Rust) && self.save_notification.is_some();
        self.rust_checks_on_save = checks && checks_on_save;
        self.rust_checks_on_load = checks && checks_on_load;

        let notification = Notification::new(
            <lsp_types::notification::Initialized as lsp_types::notification::Notification>::METHOD,
            Some(json!({})),
        );
        self.writer
            .send_with_budget(serde_json::to_string(&notification)?, Some(write_budget))?;
        self.last_used_at = Instant::now();
        self.state = ServerState::Ready;
        Ok(result)
    }

    /// Diagnostic capabilities advertised by the server. Returns `None` until
    /// `initialize()` has succeeded; returns `Some` with conservative defaults
    /// (all `false`) when the server didn't advertise diagnosticProvider.
    pub fn diagnostic_capabilities(&self) -> Option<ServerDiagnosticCapabilities> {
        self.diagnostic_capabilities_inner(None)
    }

    pub(crate) fn diagnostic_capabilities_for_file(
        &self,
        file: &Path,
    ) -> Option<ServerDiagnosticCapabilities> {
        self.diagnostic_capabilities_inner(Some(file))
    }

    fn diagnostic_capabilities_inner(
        &self,
        file: Option<&Path>,
    ) -> Option<ServerDiagnosticCapabilities> {
        let static_caps = self.diagnostic_caps.clone()?;
        if self.pull_diagnostics_disabled {
            return Some(ServerDiagnosticCapabilities::default());
        }
        if static_caps.pull_diagnostics {
            return Some(static_caps);
        }
        self.diagnostic_registrations
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .capabilities(&self.root, file)
            .or(Some(static_caps))
    }

    pub(crate) fn uses_document_pull(&self, file: Option<&Path>) -> bool {
        self.diagnostic_capabilities_inner(file)
            .is_some_and(|caps| caps.pull_diagnostics)
    }

    #[cfg(all(test, unix))]
    pub(crate) fn set_diagnostic_capabilities_for_test(
        &mut self,
        caps: ServerDiagnosticCapabilities,
    ) {
        self.diagnostic_caps = Some(caps);
    }

    #[cfg(all(test, unix))]
    pub(crate) fn register_diagnostics_for_test(&mut self, params: &Value) {
        self.diagnostic_registrations
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .record("client/registerCapability", Some(params));
    }

    pub(crate) fn start_document_diagnostic_request(
        &mut self,
        mut params: super::pull_params::AftDocumentDiagnosticParams,
    ) -> Result<(PendingLspRequest, bool), LspError> {
        let caps = if self.pull_diagnostics_disabled {
            None
        } else {
            self.diagnostic_caps
                .clone()
                .filter(|caps| caps.pull_diagnostics)
        }
        .ok_or_else(|| {
            LspError::ServerNotReady("document diagnostics are not registered for this file".into())
        })?;
        if params.identifier != caps.identifier {
            params.previous_result_id = None;
        }
        params.identifier = caps.identifier;
        let used_previous = params.previous_result_id.is_some();
        let request =
            self.start_request::<super::pull_params::AftDocumentDiagnosticRequest>(params)?;
        Ok((request, used_previous))
    }

    pub(super) fn registered_document_provider_generations(&self, file: &Path) -> Vec<u64> {
        if self.pull_diagnostics_disabled
            || self
                .diagnostic_caps
                .as_ref()
                .is_some_and(|caps| caps.pull_diagnostics)
        {
            return Vec::new();
        }
        self.diagnostic_registrations
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .document_providers(&self.root, file)
            .into_iter()
            .map(|(generation, _)| generation)
            .collect()
    }

    pub(super) fn start_registered_document_pulls(
        &mut self,
        file: &Path,
        uri: &lsp_types::Uri,
        previous: Option<&super::diagnostics::ProviderResults>,
    ) -> Vec<(u64, Result<PendingLspRequest, LspError>)> {
        if self.pull_diagnostics_disabled
            || self
                .diagnostic_caps
                .as_ref()
                .is_some_and(|caps| caps.pull_diagnostics)
        {
            return Vec::new();
        }
        let registrations = Arc::clone(&self.diagnostic_registrations);
        // Do not let an unregistration acknowledgement overtake a request
        // authorised by that registration on the FIFO writer.
        let registrations = registrations.lock().unwrap_or_else(|p| p.into_inner());
        let previous = previous.filter(|results| results.instance == self.instance);
        registrations
            .document_providers(&self.root, file)
            .into_iter()
            .map(|(generation, identifier)| {
                let previous_result_id = previous
                    .and_then(|results| {
                        results
                            .stamps
                            .iter()
                            .find(|stamp| stamp.generation == generation)
                    })
                    .and_then(|stamp| stamp.result_id.clone());
                let params = super::pull_params::AftDocumentDiagnosticParams {
                    text_document: lsp_types::TextDocumentIdentifier { uri: uri.clone() },
                    identifier,
                    previous_result_id,
                    work_done_progress_params: Default::default(),
                    partial_result_params: Default::default(),
                };
                (
                    generation,
                    self.start_request::<super::pull_params::AftDocumentDiagnosticRequest>(params),
                )
            })
            .collect()
    }

    /// Whether this server is still analyzing: Rust uses workspace/check state;
    /// enabled background-analysis producers use their work-done progress.
    pub fn diagnostics_are_provisional(&self) -> bool {
        self.watched_stale
            || self.is_unresponsive()
            || (self.uses_analysis_progress()
                && if self.uses_document_pull(None) {
                    self.analysis_progress.running()
                } else {
                    self.analysis_progress.pending()
                })
            || (matches!(&self.kind, ServerKind::Rust)
                && (!self.rust_analyzer_quiescent || self.rust_analyzer_failure.is_some()))
    }

    pub(crate) fn uses_analysis_progress(&self) -> bool {
        super::analysis_progress::uses_analysis_progress(&self.kind)
    }

    pub(crate) fn analysis_progress_authority(&self) -> Option<&'static str> {
        self.uses_analysis_progress().then(|| {
            if self.uses_document_pull(None) {
                "document_pull"
            } else {
                self.analysis_progress.authority()
            }
        })
    }

    pub(super) fn record_analysis_progress(
        &mut self,
        token: &Value,
        transition: super::analysis_progress::Transition,
        order: Option<u64>,
        diagnostics_epoch: u64,
    ) {
        if let Some(order) = order {
            if order <= self.analysis_progress.last_transition {
                return;
            }
            self.analysis_progress.last_transition = order;
        }
        self.analysis_progress
            .record(token.to_string(), transition, diagnostics_epoch);
    }

    pub(super) fn recover_analysis_progress(
        &mut self,
        shadow: super::analysis_progress::AnalysisProgressShadow,
        diagnostics_epoch: u64,
    ) {
        self.analysis_progress.recover(shadow, diagnostics_epoch);
    }

    pub(crate) fn analysis_progress_certifies(
        &self,
        file: &Path,
        epoch: u64,
        published_at: Option<Instant>,
    ) -> bool {
        !self.uses_analysis_progress()
            || (!self.uses_document_pull(Some(file))
                && self.analysis_progress.certifies(
                    &crate::path_identity::normalize_path(file),
                    epoch,
                    published_at,
                ))
    }

    pub(crate) fn has_analysis_progress(&self) -> bool {
        self.uses_analysis_progress() && self.analysis_progress.observed
    }

    pub(crate) fn note_analysis_publication(
        &mut self,
        file: &Path,
        epoch: u64,
        published_at: Option<Instant>,
    ) {
        self.analysis_progress.published(
            &crate::path_identity::normalize_path(file),
            epoch,
            published_at,
        );
    }

    pub(crate) fn analysis_progress_running(&self) -> bool {
        self.uses_analysis_progress() && self.analysis_progress.running()
    }

    pub(crate) fn note_certified_diagnostics(&mut self, no_run: bool) {
        self.analysis_progress.certified(no_run);
    }

    pub(crate) fn analysis_progress_covered_by_end(&self, epoch: u64) -> bool {
        self.analysis_progress.covered_by_end(epoch)
    }

    pub(crate) fn has_certified_analysis_report(&self) -> bool {
        self.uses_analysis_progress() && self.analysis_progress.certified_report_seen
    }

    fn note_analysis_document(&mut self, method: &str, params: &Value) {
        if !self.uses_analysis_progress() {
            return;
        }
        let Some(file) = params
            .pointer("/textDocument/uri")
            .and_then(Value::as_str)
            .and_then(|uri| uri.parse::<lsp_types::Uri>().ok())
            .and_then(|uri| crate::lsp::position::uri_to_path(&uri))
        else {
            return;
        };
        let file = crate::path_identity::normalize_path(&file);
        if self.uses_document_pull(Some(&file)) {
            self.analysis_progress.opens.remove(&file);
            return;
        }
        match method {
            "textDocument/didOpen" | "textDocument/didChange" => {
                self.analysis_progress.opened(file)
            }
            "textDocument/didClose" => {
                self.analysis_progress.input();
                self.analysis_progress.opens.remove(&file);
            }
            _ => {}
        }
    }

    pub(crate) fn diagnostic_failure(&self) -> Option<&str> {
        if self.is_unresponsive() {
            Some("server not responding")
        } else {
            self.rust_analyzer_failure.as_deref()
        }
    }

    /// A timed-out server stays alive but is not consulted until its reader
    /// observes another message. A suspended process may belong to the user.
    pub fn is_unresponsive(&self) -> bool {
        self.writer.is_unresponsive()
    }

    #[cfg(test)]
    pub(crate) fn received_message_count(&self) -> u64 {
        self.writer.received_count()
    }

    #[cfg(test)]
    pub(crate) fn mark_unresponsive_if_silent(&self, observed: u64) {
        self.writer.mark_unresponsive_if_silent(observed);
    }

    /// Recovery must reach healthy quiescence before reports regain authority.
    pub(crate) fn set_diagnostic_failure(&mut self, failure: Option<String>) {
        if failure.is_some() || self.rust_analyzer_failure.is_some() {
            self.rust_analyzer_quiescent = false;
        }
        self.rust_analyzer_failure = failure;
    }

    /// When this server last started loading the workspace manifests.
    pub(crate) fn workspace_loaded_at(&self) -> SystemTime {
        self.workspace_loaded_at
    }

    /// Enter the state of a workspace reload that was just requested at
    /// `requested_at`: the previous analysis result (a failure or warning, and
    /// quiescence) describes the old manifests, so it is dropped and the
    /// server counts as warming until rust-analyzer reports quiescence for the
    /// new load. Returns the dropped state so a reload the server refused can
    /// be undone with [`Self::restore_rust_workspace_state`].
    pub(crate) fn begin_rust_workspace_reload(
        &mut self,
        requested_at: SystemTime,
    ) -> RustWorkspaceState {
        let previous = RustWorkspaceState {
            instance: self.instance,
            quiescent: self.rust_analyzer_quiescent,
            workspace_check_owed_since: self.rust_workspace_check_owed_since,
            failure: self.rust_analyzer_failure.take(),
            warning: self.rust_analyzer_warning.take(),
            loaded_at: self.workspace_loaded_at,
            check_begins_at_load: self.rust_check_begins_at_load,
        };
        self.rust_analyzer_quiescent = false;
        // rust-analyzer checks the reloaded workspace once it is quiescent
        // again; that check is expected from then on.
        self.rust_workspace_check_owed_since = None;
        self.workspace_loaded_at = requested_at;
        self.rust_check_begins_at_load = self.rust_check_begins_read.load(Ordering::Acquire);
        previous
    }

    /// Put back the analysis state saved by
    /// [`Self::begin_rust_workspace_reload`] when the server rejected the
    /// reload request: no new load is running, so no quiescence report would
    /// ever end the warming state. State saved from another server instance
    /// is ignored: putting its quiescence and owed check on a replacement
    /// could let the replacement read as current before its first check.
    pub(crate) fn restore_rust_workspace_state(&mut self, previous: RustWorkspaceState) {
        if previous.instance != self.instance {
            return;
        }
        self.rust_analyzer_quiescent = previous.quiescent;
        self.rust_workspace_check_owed_since = previous.workspace_check_owed_since;
        self.rust_analyzer_failure = previous.failure;
        self.rust_analyzer_warning = previous.warning;
        self.workspace_loaded_at = previous.loaded_at;
        self.rust_check_begins_at_load = previous.check_begins_at_load;
    }

    /// Record a rust-analyzer server-status transition. Returns true only for
    /// first transition to quiescent after startup or failure, the boundary that
    /// makes each latest warming report authoritative.
    pub fn set_rust_analyzer_quiescent(&mut self, quiescent: bool) -> bool {
        if !matches!(&self.kind, ServerKind::Rust) || !quiescent || self.rust_analyzer_quiescent {
            return false;
        }
        self.rust_analyzer_quiescent = true;
        // rust-analyzer starts a check of the whole workspace on becoming
        // quiescent, after any check a save started during the load.
        if self.rust_checks_on_load {
            self.rust_workspace_check_owed_since = Some(Instant::now());
        }
        true
    }

    /// [`Self::record_rust_progress_with_message`] without an END message.
    #[cfg(test)]
    pub(super) fn record_rust_progress(
        &mut self,
        token: &str,
        kind: &str,
        title: Option<&str>,
        order: Option<u64>,
    ) -> bool {
        self.record_rust_progress_with_message(token, kind, title, order, None)
    }

    /// Record one rust-analyzer `$/progress` notification. Only check runs
    /// are tracked: rust-analyzer names their token `rust-analyzer/flycheck/N`
    /// and titles them with the check command (`cargo check`, `cargo clippy`).
    /// Returns true only when an END matches a tracked run. A matched END that
    /// cannot certify the current inputs (see [`Self::rust_check_end_certifies`])
    /// leaves a check owed instead of starting the barrier.
    pub(super) fn record_rust_progress_with_message(
        &mut self,
        token: &str,
        kind: &str,
        title: Option<&str>,
        order: Option<u64>,
        end_message: Option<&str>,
    ) -> bool {
        if !matches!(&self.kind, ServerKind::Rust) {
            return false;
        }
        match kind {
            "begin" => {
                if is_rust_check_progress(token, title) {
                    let ordinal = if let Some(order) = order {
                        let Some((ordinal, began)) = self
                            .rust_check_begin_receipts
                            .lock()
                            .ok()
                            .and_then(|mut receipts| receipts.remove(&order))
                        else {
                            return false;
                        };
                        if let Some(cache) = self.completed_rust_check.as_mut() {
                            cache.begin_off_lock(began);
                        }
                        ordinal
                    } else {
                        self.rust_check_begins_read.load(Ordering::Acquire)
                    };
                    self.rust_flycheck_lost = false;
                    self.rust_flycheck_running.insert(
                        token.to_string(),
                        RustCheckBegin {
                            ordinal,
                            receive_order: order,
                        },
                    );
                    self.rust_flycheck_started_at = Some(Instant::now());
                    // A check run reads the files from disk as they are now,
                    // so it gives the results the expected workspace check
                    // would have, whatever started it.
                    if ordinal > self.rust_check_begins_at_load {
                        self.rust_workspace_check_owed_since = None;
                    }
                    // For the same reason a run the server announced after a
                    // save was sent covers the saved contents, whatever
                    // started it. Order is judged by when the reader read the
                    // announcement, not by when it is drained here: a run
                    // announced before the save sits in the event channel
                    // until a caller drains it, and checked the files before
                    // the edit. A save deferred and not sent yet is still
                    // expected: this run may have begun before rust-analyzer
                    // received the watcher's change.
                    if self
                        .rust_save
                        .as_ref()
                        .and_then(|save| save.begins_read_at_send)
                        .is_some_and(|read_at_send| ordinal > read_at_send)
                    {
                        self.rust_save = None;
                    }
                }
            }
            "end" => {
                if let Some(begin) = self.rust_flycheck_running.remove(token) {
                    if !self.rust_check_end_certifies(&begin, end_message) {
                        self.owe_rust_check_after_uncertified_end();
                        return true;
                    }
                    if let Some(cache) = self.completed_rust_check.as_mut() {
                        cache.finished = true;
                    }
                    self.rust_completed_check_begin = Some(
                        self.rust_completed_check_begin
                            .map_or(begin.ordinal, |previous| previous.max(begin.ordinal)),
                    );
                    self.start_rust_check_barrier();
                    return true;
                }
            }
            _ => {}
        }
        false
    }

    pub(super) fn lose_flycheck_progress(&mut self, through: u64) {
        // Keep BEGIN receipts newer than the overflow's last discarded event.
        // Their ordinals still have to match the notifications in the queue.
        let mut lost =
            !self.rust_flycheck_running.is_empty() || self.rust_completed_check_begin.is_some();
        if let Ok(mut receipts) = self.rust_check_begin_receipts.lock() {
            receipts.retain(|&order, _| {
                lost |= order <= through;
                order > through
            });
        }
        if lost {
            self.rust_flycheck_running.clear();
            self.rust_completed_check_begin = None;
            self.rust_flycheck_started_at = None;
            self.rust_flycheck_finished_at = None;
            self.discard_rust_check_barrier();
            self.rust_save = None;
            self.rust_workspace_check_owed_since = None;
            self.rust_flycheck_lost = true;
        }
    }

    #[cfg(all(unix, any(test, feature = "test-support")))]
    pub(super) fn receive_flycheck_begin_for_test(&self, order: u64, began: SystemTime) {
        let ordinal = self.rust_check_begins_read.fetch_add(1, Ordering::SeqCst) + 1;
        self.rust_check_begin_receipts
            .lock()
            .unwrap()
            .insert(order, (ordinal, began));
    }

    /// When a finished check whose fingerprint capture is ready may be saved.
    /// Only a successful, timely status reply after the check's END sets
    /// `rust_flycheck_finished_at` (see `finish_rust_check_barrier`), so a
    /// check whose barrier is pending, failed or never sent is never saved.
    pub(super) fn rust_publish_settle_deadline(&self) -> Option<Instant> {
        self.completed_rust_check
            .as_ref()
            .filter(|cache| cache.finished)?;
        if self.rust_check_barrier.is_some() {
            return None;
        }
        self.rust_flycheck_finished_at
            .map(|finished| finished + FLYCHECK_PUBLISH_SETTLE)
    }

    pub(super) fn has_lost_flycheck(&self) -> bool {
        self.rust_flycheck_lost
    }

    /// How this server wants to be told that a document was saved, or `None`
    /// when it did not ask to hear about saves.
    pub(crate) fn save_notification(&self) -> Option<SaveNotification> {
        self.save_notification
    }

    /// Whether rust-analyzer has begun at least one check run. Before that,
    /// nothing it pushed carries compiler results.
    pub(crate) fn rust_check_seen(&self) -> bool {
        self.rust_flycheck_started_at.is_some()
    }

    /// Record that a `textDocument/didSave` for `uri` was just sent. For
    /// rust-analyzer this starts a new `cargo check`, and the check results
    /// published so far describe the files before the save; see
    /// [`Self::rust_check_state`].
    pub(crate) fn record_save_sent(&mut self, uri: &lsp_types::Uri) {
        self.record_save_sent_at(
            uri,
            Instant::now(),
            self.rust_check_begins_read.load(Ordering::SeqCst),
        );
    }

    fn record_save_sent_at(&mut self, uri: &lsp_types::Uri, at: Instant, begins_read: u64) {
        if self.rust_checks_on_save {
            self.rust_last_saved = Some(uri.clone());
            self.rust_save = Some(RustSaveRequest {
                allow_resend: true,
                uri: uri.clone(),
                due_at: None,
                last_sent_at: Some(at),
                sends: 1,
                begins_read_at_send: Some(begins_read),
            });
        }
    }

    pub(super) fn make_rust_save_one_shot(&mut self) {
        if let Some(save) = self.rust_save.as_mut() {
            save.allow_resend = false;
        }
    }

    /// Ask for a `textDocument/didSave` of `uri` to be sent to rust-analyzer
    /// a little later instead of now, for a change reported by the file
    /// watcher. rust-analyzer 1.98 drops the check a save asks for when the
    /// save arrives right after a `workspace/didChangeWatchedFiles` for the
    /// same file (measured: at once, no check; one second later, a check), so
    /// the save is sent from [`Self::take_rust_save_to_send`] once
    /// [`EXTERNAL_SAVE_DELAY`] has passed. The check counts as requested from
    /// now on.
    pub(crate) fn owe_rust_save(&mut self, uri: &lsp_types::Uri) {
        if self.rust_checks_on_save {
            let now = Instant::now();
            self.rust_save = Some(RustSaveRequest {
                allow_resend: true,
                uri: uri.clone(),
                due_at: Some(now + EXTERNAL_SAVE_DELAY),
                last_sent_at: None,
                sends: 0,
                begins_read_at_send: None,
            });
        }
    }

    /// The document to send a `textDocument/didSave` for now, if any: a save
    /// that was deferred (see [`Self::owe_rust_save`]) and is due, or a save
    /// that started no check run within [`SAVE_RESEND_AFTER`] and may be sent
    /// again (at most [`MAX_SAVE_SENDS`] times in all). The caller sends it
    /// and then calls [`Self::mark_rust_save_sent`].
    pub(crate) fn take_rust_save_to_send(&self, now: Instant) -> Option<lsp_types::Uri> {
        let save = self.rust_save.as_ref()?;
        let due = match (save.due_at, save.last_sent_at) {
            (Some(due_at), _) => now >= due_at,
            (None, Some(sent)) => {
                save.allow_resend
                    && save.sends < MAX_SAVE_SENDS
                    && now.saturating_duration_since(sent) >= SAVE_RESEND_AFTER
            }
            (None, None) => false,
        };
        due.then(|| save.uri.clone())
    }

    /// Record a deferred save or resend attempt, remembering the document
    /// when the notification was sent.
    pub(crate) fn mark_rust_save_sent(&mut self, now: Instant, sent: bool) {
        let begins_read = self.rust_check_begins_read.load(Ordering::SeqCst);
        if let Some(save) = self.rust_save.as_mut() {
            if sent {
                self.rust_last_saved = Some(save.uri.clone());
            }
            save.due_at = None;
            save.last_sent_at = Some(now);
            save.sends = save.sends.saturating_add(1);
            save.begins_read_at_send.get_or_insert(begins_read);
        }
    }

    /// Whether rust-analyzer's published diagnostics carry the compiler's
    /// results for the files as they are now.
    ///
    /// [`RustCheckState::Running`] while a check runs, waits for its Worker
    /// reply, or settles after that reply. Also running within the deadline
    /// for a check that has not started yet, whether expected after a save
    /// or after the workspace becomes quiescent. Until then the published
    /// compiler errors can describe files from before the save.
    ///
    /// [`RustCheckState::Unreported`] if the Worker reply failed or did not
    /// arrive in time, or if an expected check has not begun by its deadline:
    /// [`SAVE_CHECK_START_GRACE`] after the last of
    /// [`MAX_SAVE_SENDS`] sends of a save, or
    /// [`WORKSPACE_CHECK_START_DEADLINE`] after quiescence. A late start and
    /// a check that never comes look the same from here, and in neither case
    /// do the published results describe the current files, so they are
    /// never reported as current.
    ///
    /// [`RustCheckState::Current`] otherwise, for other servers, for a server
    /// still warming (that state is tracked separately), and when the
    /// server's settings run no check that would be expected (see
    /// [`rust_check_triggers`]).
    pub(crate) fn rust_check_state(
        &self,
        now: Instant,
        publish_settle: Duration,
    ) -> RustCheckState {
        if !matches!(&self.kind, ServerKind::Rust)
            || (!self.rust_analyzer_quiescent && self.rust_check_barrier.is_none())
        {
            return RustCheckState::Current;
        }
        if !self.rust_flycheck_running.is_empty() {
            return RustCheckState::Running;
        }
        if let Some(save) = &self.rust_save {
            let awaiting = match save.last_sent_at {
                None => true,
                Some(sent) => {
                    (save.allow_resend && save.sends < MAX_SAVE_SENDS)
                        || now.saturating_duration_since(sent) < SAVE_CHECK_START_GRACE
                }
            };
            return if awaiting {
                RustCheckState::Running
            } else {
                RustCheckState::Unreported
            };
        }
        if let Some(owed_since) = self.rust_workspace_check_owed_since {
            return if now.saturating_duration_since(owed_since) < WORKSPACE_CHECK_START_DEADLINE {
                RustCheckState::Running
            } else {
                RustCheckState::Unreported
            };
        }
        if let Some(barrier) = &self.rust_check_barrier {
            return barrier.check_state(now);
        }
        // An ended check whose certification is still on its worker has
        // compiler results that are not certified yet.
        if self
            .completed_rust_check
            .as_ref()
            .is_some_and(|cache| cache.certification_pending())
        {
            return RustCheckState::Running;
        }
        match self.rust_flycheck_finished_at {
            Some(finished) if now.saturating_duration_since(finished) < publish_settle => {
                RustCheckState::Running
            }
            _ if self.rust_flycheck_lost => RustCheckState::Unreported,
            _ => RustCheckState::Current,
        }
    }

    /// The earliest moment after `now` at which [`Self::rust_check_state`]
    /// or [`Self::take_rust_save_to_send`] can give a different answer with
    /// no new message from the server. Every other change follows an event.
    pub(crate) fn rust_check_next_timed_change(
        &self,
        now: Instant,
        publish_settle: Duration,
    ) -> Option<Instant> {
        if !matches!(&self.kind, ServerKind::Rust) {
            return None;
        }
        let mut times = Vec::with_capacity(4);
        if let Some(save) = &self.rust_save {
            times.extend(save.due_at);
            if let Some(sent) = save.last_sent_at {
                if save.allow_resend {
                    times.push(sent + SAVE_RESEND_AFTER);
                }
                times.push(sent + SAVE_CHECK_START_GRACE);
            }
        }
        if let Some(owed_since) = self.rust_workspace_check_owed_since {
            times.push(owed_since + WORKSPACE_CHECK_START_DEADLINE);
        }
        if let Some(finished) = self.rust_flycheck_finished_at {
            times.push(finished + publish_settle);
        }
        times.extend(self.rust_check_barrier_deadline());
        times.extend(
            self.completed_rust_check
                .as_ref()
                .and_then(|cache| cache.certification_deadline()),
        );
        times.into_iter().filter(|time| *time > now).min()
    }

    /// Authority for a clean whole-workspace compiler result without reports.
    /// Current alone also describes absence of progress, so require a real
    /// matching begin/end after the latest load. Current additionally proves
    /// no save is owed, no check is running, and final publishes have settled;
    /// save begin ordinals reject a check announced before that save.
    pub(crate) fn rust_check_completed_current(
        &self,
        now: Instant,
        publish_settle: Duration,
    ) -> bool {
        matches!(&self.kind, ServerKind::Rust)
            && self.rust_analyzer_quiescent
            && self.rust_analyzer_failure.is_none()
            && self
                .rust_completed_check_begin
                .is_some_and(|begin| begin > self.rust_check_begins_at_load)
            && self.rust_check_state(now, publish_settle) == RustCheckState::Current
    }

    #[cfg(any(test, feature = "test-support"))]
    pub(super) fn completed_rust_check_ordinal(&self) -> Option<u64> {
        self.rust_completed_check_begin
            .filter(|_| self.rust_check_completed_current(Instant::now(), FLYCHECK_PUBLISH_SETTLE))
    }

    /// When a check was expected and did not begin by its deadline
    /// ([`Self::rust_check_state`] reports [`RustCheckState::Unreported`]),
    /// ask rust-analyzer for it again, so a new caller waits with a fresh
    /// deadline. Without this, a check that never began would leave every
    /// later request unknown, and the "retry" each of them suggests could
    /// never succeed. A save is queued to be sent again by
    /// [`Self::take_rust_save_to_send`]. The caller sends
    /// [`RustAnalyzerRunFlycheck`] for the returned target, if any. When only
    /// the status reply after the latest END failed or timed out, the status
    /// request is retried once instead.
    pub(super) fn rearm_unreported_rust_check(
        &mut self,
        now: Instant,
        open_rust_document: impl FnOnce() -> Option<lsp_types::Uri>,
    ) -> Option<RustCheckRetryTarget> {
        if self.rust_check_state(now, Duration::ZERO) != RustCheckState::Unreported {
            return None;
        }
        if self.retry_failed_rust_check_barrier() {
            return None;
        }
        if let Some(save) = self.rust_save.as_mut() {
            if !save.allow_resend {
                return None;
            }
            save.due_at = Some(now);
            save.last_sent_at = None;
            save.sends = 0;
            return None;
        }
        let target = if self.rust_checks_on_save && !self.rust_checks_on_load {
            // With check.workspace off, rust-analyzer ignores a document-less
            // runFlycheck. Without a package document keep the result unknown
            // rather than wait on a check the server will never start.
            let uri = self
                .rust_last_saved
                .as_ref()
                .filter(|uri| super::position::uri_to_path(uri).is_some_and(|path| path.is_file()))
                .cloned()
                .or_else(open_rust_document)?;
            RustCheckRetryTarget::Document(uri)
        } else {
            RustCheckRetryTarget::Workspace
        };
        self.rust_workspace_check_owed_since = Some(now);
        Some(target)
    }

    /// Whether the server has registered for watched-file notifications.
    /// `didChangeWatchedFiles` is a client capability, not a static server capability.
    pub fn supports_watched_files(&self) -> bool {
        self.has_watched_file_registration()
    }

    /// Whether this server currently has an active dynamic watched-file
    /// registration. This, not the initialize-time capability shape, controls
    /// whether `workspace/didChangeWatchedFiles` may be sent.
    pub fn has_watched_file_registration(&self) -> bool {
        self.watched_file_registrations
            .lock()
            .map(|registrations| !registrations.is_empty())
            .unwrap_or(false)
    }

    /// Every watcher from the server's current dynamic registrations, or
    /// `None` when it holds none. An empty registered set still represents an
    /// active subscription, but matches no files.
    pub(crate) fn registered_file_watchers(&self) -> Option<RegisteredFileWatchers> {
        let registrations = self.watched_file_registrations.lock().ok()?;
        if registrations.is_empty() {
            return None;
        }
        Some(RegisteredFileWatchers {
            watchers: registrations.values().flatten().cloned().collect(),
        })
    }

    /// Send a request and wait for the response.
    pub fn send_request<R>(&mut self, params: R::Params) -> Result<R::Result, LspError>
    where
        R: lsp_types::request::Request,
        R::Params: serde::Serialize,
        R::Result: DeserializeOwned,
    {
        self.ensure_can_send()?;

        let value = self.send_request_value(R::METHOD, params)?;
        serde_json::from_value(value).map_err(Into::into)
    }

    /// Send a request and wait up to `timeout` for the response. If the local
    /// deadline expires, remove the pending response handler and notify the
    /// server with `$/cancelRequest` so it can stop work.
    pub fn send_request_with_timeout<R>(
        &mut self,
        params: R::Params,
        timeout: Duration,
    ) -> Result<R::Result, LspError>
    where
        R: lsp_types::request::Request,
        R::Params: serde::Serialize,
        R::Result: DeserializeOwned,
    {
        self.ensure_can_send()?;

        let value = self.send_request_value_with_timeout(R::METHOD, params, timeout)?;
        serde_json::from_value(value).map_err(Into::into)
    }

    fn send_request_value<P>(&mut self, method: &'static str, params: P) -> Result<Value, LspError>
    where
        P: serde::Serialize,
    {
        self.send_request_value_with_timeout(method, params, INTERACTIVE_REQUEST_TIMEOUT)
    }

    fn send_request_value_with_timeout<P>(
        &mut self,
        method: &'static str,
        params: P,
        timeout: Duration,
    ) -> Result<Value, LspError>
    where
        P: serde::Serialize,
    {
        self.start_request_value(method, params)?.wait(timeout)
    }

    /// Write a request to the server and return a handle for its response.
    /// Waiting on the handle needs no access to the client, so a caller that
    /// reached the client through the language-server manager lock can
    /// release that lock while the server works on the request.
    pub(crate) fn start_request<R>(
        &mut self,
        params: R::Params,
    ) -> Result<PendingLspRequest, LspError>
    where
        R: lsp_types::request::Request,
        R::Params: serde::Serialize,
    {
        self.start_request_value(R::METHOD, params)
    }

    pub(super) fn observed_wire_order(&self) -> u64 {
        self.writer.observed_order()
    }

    pub(super) fn start_request_value<P>(
        &mut self,
        method: &'static str,
        params: P,
    ) -> Result<PendingLspRequest, LspError>
    where
        P: serde::Serialize,
    {
        self.start_request_value_with_budget(method, params, None)
    }

    fn start_request_value_with_budget<P>(
        &mut self,
        method: &'static str,
        params: P,
        startup: Option<InitializeWrite>,
    ) -> Result<PendingLspRequest, LspError>
    where
        P: serde::Serialize,
    {
        if self.watched_stale && method != "shutdown" {
            return Err(LspError::ServerNotReady("server not found".into()));
        }
        self.ensure_can_send()?;

        let id = RequestId::Int(self.next_id.fetch_add(1, Ordering::Relaxed));
        let (tx, rx) = bounded(1);
        {
            let marker = self.reopen_request_marker();
            let mut pending = self.lock_pending()?;
            pending.insert(id.clone(), PendingResponse::Request(tx, marker));
        }

        let received_before_request = self.writer.received_count();
        let params = serde_json::to_value(params)?;
        let request = Request::new(id.clone(), method, (!params.is_null()).then_some(params));
        if let Err(err) = self
            .writer
            .send_with_budget(serde_json::to_string(&request)?, startup)
        {
            self.remove_pending(&id);
            return Err(err);
        }
        self.last_used_at = Instant::now();
        Ok(PendingLspRequest {
            id,
            method,
            kind: self.kind.clone(),
            rx,
            pending: Arc::clone(&self.pending),
            writer: self.writer.clone(),
            received_before_request,
        })
    }

    pub(super) fn mark_watched_stale(&mut self) {
        self.watched_stale = true;
    }

    pub(super) fn watched_stale(&self) -> bool {
        self.watched_stale
    }

    /// Clone the installed writer and rust-analyzer check-begin counter for
    /// startup replay. The worker captures each save's write time and current
    /// counter value without waiting for the manager lock.
    pub(crate) fn startup_notification_writer(
        &self,
    ) -> Result<(LspWriter, Arc<AtomicU64>), LspError> {
        self.ensure_can_send()?;
        Ok((
            self.writer.clone(),
            Arc::clone(&self.rust_check_begins_read),
        ))
    }

    pub(crate) fn record_startup_sync(
        &mut self,
        uri: &lsp_types::Uri,
        opened: bool,
        saved: Option<(Instant, u64)>,
    ) {
        self.last_used_at = Instant::now();
        self.note_analysis_document(
            if opened {
                "textDocument/didOpen"
            } else {
                "textDocument/didChange"
            },
            &json!({"textDocument": {"uri": uri.as_str()}}),
        );
        if let Some((at, begins_read)) = saved {
            self.record_save_sent_at(uri, at, begins_read);
        }
    }

    /// Send a notification (fire-and-forget).
    pub fn send_notification<N>(&mut self, params: N::Params) -> Result<(), LspError>
    where
        N: lsp_types::notification::Notification,
        N::Params: serde::Serialize,
    {
        self.send_notification_ordered::<N>(params).map(|_| ())
    }

    pub(crate) fn send_notification_ordered<N>(
        &mut self,
        params: N::Params,
    ) -> Result<u64, LspError>
    where
        N: lsp_types::notification::Notification,
        N::Params: serde::Serialize,
    {
        self.ensure_can_send()?;
        let params = serde_json::to_value(params)?;
        let notification = Notification::new(N::METHOD, (!params.is_null()).then_some(params));
        if matches!(
            N::METHOD,
            "textDocument/didOpen"
                | "textDocument/didChange"
                | "textDocument/didSave"
                | "textDocument/didClose"
                | "workspace/didChangeWatchedFiles"
        ) {
            self.note_diagnostic_input();
        }
        let order = self
            .writer
            .send_ordered(serde_json::to_string(&notification)?);
        #[cfg(feature = "test-hooks")]
        if N::METHOD == "rust-analyzer/runFlycheck" {
            if let Ok(sent_order) = &order {
                super::completed_rust_check::trace::wait_before_recording_run_flycheck(
                    &self.root,
                    *sent_order,
                );
            }
        }
        if rust_check_inputs::is_rust_check_input(N::METHOD) {
            self.note_rust_check_input(order.as_ref().ok().copied());
        }
        if self.kind == ServerKind::SourceKit
            && N::METHOD == "workspace/didChangeWatchedFiles"
            && super::sourcekit::watched_swift_input(&self.root, notification.params.as_ref())
        {
            self.sourcekit_index.note_change(
                order
                    .as_ref()
                    .copied()
                    .unwrap_or_else(|_| self.writer.observed_order()),
            );
        }
        let order = order?;
        if matches!(
            N::METHOD,
            "textDocument/didOpen" | "textDocument/didChange" | "textDocument/didSave"
        ) {
            self.last_used_at = Instant::now();
        }
        self.note_analysis_document(
            N::METHOD,
            notification.params.as_ref().unwrap_or(&Value::Null),
        );
        Ok(order)
    }

    pub(crate) fn last_used_at(&self) -> Instant {
        self.last_used_at
    }

    pub(super) fn diagnostic_input_generation(&self) -> u64 {
        self.diagnostic_input_generation
    }

    fn note_diagnostic_input(&mut self) {
        // Count before sending: a write that times out can still reach the server.
        self.diagnostic_input_generation = self.diagnostic_input_generation.wrapping_add(1);
    }

    pub(crate) fn has_pending_requests(&self) -> bool {
        self.pending
            .lock()
            .map_or(true, |pending| pending.values().any(|response| {
                !matches!(response, PendingResponse::ReopenBarrier(barrier) if !barrier.is_live(Instant::now()))
            }))
    }

    pub(super) fn can_reclaim_worker_analyzer(&self) -> bool {
        self._rust_analyzer_permit.is_some()
            && self.state == ServerState::Ready
            && !self.has_pending_requests()
            && self.rust_flycheck_running.is_empty()
            && !self.rust_flycheck_lost
            // A flycheck start notification can reach the reader before the manager records it.
            && self.rust_check_begin_receipts.lock().is_ok_and(|receipts| receipts.is_empty())
    }

    #[cfg(any(test, feature = "test-support"))]
    pub(crate) fn set_last_used_at_for_test(&mut self, at: Instant) {
        self.last_used_at = at;
    }

    /// Send `textDocument/didChange` carrying the whole document (see
    /// [`full_did_change_message`]). Production senders need the order and
    /// call [`Self::send_full_did_change_ordered`]; tests that only need the
    /// send use this.
    #[cfg(test)]
    pub(crate) fn send_full_did_change(
        &mut self,
        uri: &lsp_types::Uri,
        version: i32,
        text: &str,
    ) -> Result<(), LspError> {
        self.send_full_did_change_ordered(uri, version, text)
            .map(|_| ())
    }

    /// [`Self::send_full_did_change`], returning the send's position in the
    /// writer's order so diagnostics can be matched to this exact content.
    pub(crate) fn send_full_did_change_ordered(
        &mut self,
        uri: &lsp_types::Uri,
        version: i32,
        text: &str,
    ) -> Result<u64, LspError> {
        self.ensure_can_send()?;
        let json = full_did_change_message(uri, version, text)?;
        self.note_diagnostic_input();
        let order = self.writer.send_ordered(json);
        self.note_rust_check_input(order.as_ref().ok().copied());
        self.note_sourcekit_document_change(uri, &order);
        let order = order?;
        crate::slog_info!(
            "lsp_protocol server={} root={} instance={:?} method=textDocument/didChange event=sent uri={} document_version={version}",
            self.kind.id_str(),
            self.root.display(),
            self.instance,
            uri.as_str(),
        );
        // A document change is use: it keeps this server from the per-server
        // idle stop, like every other didOpen/didChange/didSave sender.
        self.last_used_at = Instant::now();
        self.note_analysis_document(
            "textDocument/didChange",
            &json!({"textDocument": {"uri": uri.as_str()}}),
        );
        Ok(order)
    }

    /// Send `textDocument/didSave`, with the borrowed text when given (see
    /// [`did_save_message`]).
    pub(crate) fn send_did_save_borrowed(
        &mut self,
        uri: &lsp_types::Uri,
        text: Option<&str>,
    ) -> Result<(), LspError> {
        self.ensure_can_send()?;
        let json = did_save_message(uri, text)?;
        self.note_diagnostic_input();
        let sent = self.writer.send_ordered(json);
        self.note_rust_check_input(sent.as_ref().ok().copied());
        self.note_sourcekit_document_change(uri, &sent);
        sent?;
        self.last_used_at = Instant::now();
        Ok(())
    }

    fn note_sourcekit_document_change(
        &mut self,
        uri: &lsp_types::Uri,
        order: &Result<u64, LspError>,
    ) {
        if self.kind == ServerKind::SourceKit
            && super::sourcekit::contains_swift_input(&self.root, uri)
        {
            self.sourcekit_index.note_change(
                order
                    .as_ref()
                    .copied()
                    .unwrap_or_else(|_| self.writer.observed_order()),
            );
        }
    }

    /// Stop the client, using the LSP shutdown handshake unless the server is shared.
    pub fn shutdown(&mut self) -> Result<(), LspError> {
        self.shutdown_with_request_timeout(HANDSHAKE_REQUEST_TIMEOUT)
    }

    /// Idle reclaim must not sit on the initialize-length Shutdown handshake.
    /// A short request timeout falls through to the kill-if-still-running error
    /// path so the detached reap thread finishes within `SHUTDOWN_TIMEOUT`.
    pub(crate) fn shutdown_for_idle_reap(&mut self) -> Result<(), LspError> {
        self.shutdown_with_request_timeout(EXIT_POLL_INTERVAL)
    }

    fn shutdown_with_request_timeout(&mut self, request_timeout: Duration) -> Result<(), LspError> {
        if self.teardown == TeardownMode::DisconnectOnly {
            return self.disconnect_proxy();
        }
        let result = self.shutdown_child(request_timeout);
        if self.try_wait_child().ok().flatten().is_some() {
            self._rust_analyzer_permit.take();
        }
        result
    }

    fn shutdown_child(&mut self, request_timeout: Duration) -> Result<(), LspError> {
        if self.state == ServerState::Exited {
            return Ok(());
        }

        if self.try_wait_child()?.is_some() {
            self.state = ServerState::Exited;
            return Ok(());
        }

        let request = match self.start_request::<lsp_types::request::Shutdown>(()) {
            Ok(request) => request,
            Err(err) => return self.abort_live_child_after_shutdown_error(err),
        };
        if let Err(err) = request.wait(request_timeout) {
            self.state = ServerState::ShuttingDown;
            if matches!(err, LspError::ServerDisconnected(_)) {
                return self.abort_live_child_after_shutdown_error(err);
            }
            if matches!(err, LspError::Timeout(_)) && self.try_wait_child()?.is_some() {
                self.state = ServerState::Exited;
                return Err(LspError::ServerDisconnected(
                    "server exited during shutdown".into(),
                ));
            }
            return self.abort_live_child_after_shutdown_error(err);
        }

        if let Err(err) = self.send_notification::<lsp_types::notification::Exit>(()) {
            // A server may exit as soon as it has answered `shutdown`, closing
            // its stdin before `exit` is written. That is still a clean
            // shutdown, so wait for the exit below instead of failing it.
            let closed_after_answer =
                matches!(&err, LspError::Io(io) if io.kind() == std::io::ErrorKind::BrokenPipe);
            if !closed_after_answer {
                return self.abort_live_child_after_shutdown_error(err);
            }
        }
        self.state = ServerState::ShuttingDown;

        let deadline = Instant::now() + SHUTDOWN_TIMEOUT;
        loop {
            if self.try_wait_child()?.is_some() {
                self.state = ServerState::Exited;
                return Ok(());
            }
            if Instant::now() >= deadline {
                // Kill the entire process group, not just the wrapper PID, so
                // npm-wrapped servers (biome's `node biome lsp-proxy` spawns
                // a separate cli-darwin-arm64 child) don't leak orphans.
                self.stop_child();
                self.state = ServerState::Exited;
                return Err(LspError::Timeout(format!(
                    "timed out waiting for {:?} to exit; did not exit within {}ms; killed and reaped",
                    self.kind,
                    SHUTDOWN_TIMEOUT.as_millis(),
                )));
            }
            thread::sleep(EXIT_POLL_INTERVAL);
        }
    }

    pub fn stderr_tail(&self) -> String {
        self.stderr_tail
            .lock()
            .map(|tail| stderr_tail_to_string(&tail))
            .unwrap_or_default()
    }

    pub fn child_exited(&mut self) -> bool {
        self.child_exit_status().is_some()
    }

    pub fn child_exit_status(&mut self) -> Option<std::process::ExitStatus> {
        let status = self.try_wait_child().ok().flatten();
        if status.is_some() {
            self._rust_analyzer_permit.take();
        }
        status
    }

    pub(crate) fn child_pid(&self) -> u32 {
        self.child_pid
    }

    pub(super) fn child_process(&self) -> super::child_registry::TrackedProcess {
        self.child_process.clone()
    }

    pub(super) fn retain_capacity_slot(&self, slot: Arc<super::manager::ServerCapacitySlot>) {
        self.child_registry
            .retain_capacity_slot(&self.child_process, slot);
    }

    pub(super) fn track_initialize_cancellation(
        &self,
        cancellation: Option<Arc<InitializeCancellation>>,
    ) {
        self.child_registry
            .set_initialize_cancellation(&self.child_process, cancellation);
    }

    fn try_wait_child(&mut self) -> io::Result<Option<std::process::ExitStatus>> {
        self.child_registry
            .try_wait_client(&self.child_process, &mut self.child)
    }

    fn stop_child(&mut self) {
        stop_tracked_child(&self.child_registry, &self.child_process, &mut self.child);
    }

    /// Stop the timed-out child before publishing a failure that can be retried.
    pub(super) fn stop_after_initialize_timeout(&mut self) -> bool {
        tracing::info!(
            server = self.kind.id_str(), path = %self.root.display(), reason = "timeout",
            "language server initialization was cancelled after the handshake timed out"
        );
        // A shared daemon may be a descendant of the proxy. Use the same
        // stdin disconnect and proxy-only fallback as shutdown, not a tree kill.
        if self.teardown == TeardownMode::DisconnectOnly {
            if let Err(err) = self.disconnect_proxy() {
                tracing::warn!(
                    server = self.kind.id_str(), pid = self.child_pid, error = %err,
                    "timed-out language server proxy could not be disconnected; using crash retry backoff"
                );
                return false;
            }
            return true;
        }
        self.stop_child();
        if self.child_exited() {
            return true;
        }
        tracing::warn!(
            pid = self.child_pid, server = self.kind.id_str(), path = %self.root.display(),
            "timed-out language server could not be confirmed stopped; using crash retry backoff"
        );
        false
    }

    pub(super) fn wait_for_biome_startup_registration(&self, timeout: Duration) -> bool {
        let Some(sent) = &self.biome_startup_registration_sent else {
            return false;
        };
        let deadline = Instant::now() + timeout;
        while !sent.load(Ordering::Acquire) {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return false;
            }
            thread::sleep(remaining.min(Duration::from_millis(5)));
        }
        true
    }

    fn disconnect_proxy(&mut self) -> Result<(), LspError> {
        let launcher_error = self.child_process.proxy_launcher_reap_error();
        if self.state == ServerState::Exited {
            return launcher_error.map_or(Ok(()), Err);
        }
        let was_ready = self.state == ServerState::Ready;
        if was_ready {
            // If Biome is still waiting for a startup reply when the socket
            // closes, its connection handler may never drop the session.
            self.wait_for_biome_startup_registration(BIOME_STARTUP_DRAIN_GRACE);
        }
        // Biome forwards stdin EOF to its daemon socket. The stdout reader
        // holds a writer clone until EOF itself, so dropping the client alone
        // cannot send stdin EOF while the daemon still holds stdout open.
        self.writer.close_stdin();
        let exited = self.wait_for_exit(PROXY_DISCONNECT_GRACE).is_some() || {
            // On Unix the verified group includes npm's proxy launcher and
            // its native proxy, but not Biome's daemon, which uses setsid.
            #[cfg(unix)]
            self.child_registry.signal_client(&self.child_process, true);
            // Do not use taskkill /T: the Windows daemon can be a descendant.
            // The owned handle names the original child even if its PID is reused.
            #[cfg(not(unix))]
            let _ = self.child.kill();
            self.wait_for_exit(PROXY_DISCONNECT_GRACE).is_some()
        };
        self.state = ServerState::Exited;
        if let Some(error) = launcher_error {
            return Err(error);
        }
        if !exited {
            return Err(LspError::ProxyNotReaped(format!(
                "{} proxy pid={} was not reaped after closing stdin and attempting force termination",
                self.kind.id_str(),
                self.child_pid
            )));
        }
        if was_ready {
            crate::slog_info!(
                "lsp disconnect-only teardown server={} root={} pid={}: reaped ready proxy without waiting for the shared daemon",
                self.kind.id_str(),
                self.root.display(),
                self.child_pid,
            );
        }
        Ok(())
    }

    /// Which part of its life this server is in, for exit reports.
    pub fn phase(&self) -> ServerPhase {
        match self.state {
            ServerState::Starting => ServerPhase::Spawn,
            ServerState::Initializing => ServerPhase::Initialize,
            ServerState::Ready | ServerState::ShuttingDown | ServerState::Exited => {
                ServerPhase::Running
            }
        }
    }

    /// Poll for the child's exit for up to `timeout`, returning its status if
    /// it exited in that time. Does not kill the child.
    pub fn wait_for_exit(&mut self, timeout: Duration) -> Option<std::process::ExitStatus> {
        let deadline = Instant::now() + timeout;
        loop {
            if let Some(status) = self.child_exit_status() {
                return Some(status);
            }
            if Instant::now() >= deadline {
                return None;
            }
            thread::sleep(Duration::from_millis(5));
        }
    }

    /// Build the exit report for this process. Waits briefly for the stderr
    /// reader to reach end-of-file so the server's last words are included.
    pub fn exit_report(
        &self,
        phase: ServerPhase,
        status: Option<std::process::ExitStatus>,
        killed_by_aft: bool,
    ) -> ServerExitReport {
        let elapsed = self.spawned_at.elapsed();
        let deadline = Instant::now() + STDERR_EOF_WAIT;
        while !self.stderr_closed.load(Ordering::Acquire) && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(5));
        }
        ServerExitReport {
            kind: self.kind.clone(),
            root: self.root.clone(),
            pid: self.child_pid,
            phase,
            status,
            killed_by_aft,
            elapsed,
            command: self.command_display.clone(),
            stderr_tail: self.stderr_tail(),
        }
    }

    /// Reap a client whose reader stopped and describe how the process ended.
    /// After a clean end-of-file the process is normally already exiting, so
    /// give it a moment to report its own status before killing it.
    pub(crate) fn reap_with_report(&mut self, reason: &ServerExitReason) -> ServerExitReport {
        let phase = self.phase();
        if matches!(reason, ServerExitReason::Eof) {
            let _ = self.wait_for_exit(STDERR_EOF_WAIT);
        }
        match self.reap_after_reader_exit(reason) {
            ReaderExitReap::AlreadyExited(status) => self.exit_report(phase, Some(status), false),
            ReaderExitReap::KilledWhileAlive => {
                let killed_status = self.try_wait_child().ok().flatten();
                self.exit_report(phase, killed_status, true)
            }
        }
    }

    /// If the child is still running, kill its process group and wait bounded.
    /// The caller logs whether this was a real exit or a reader death that
    /// left the child alive.
    pub(crate) fn reap_after_reader_exit(&mut self, _reason: &ServerExitReason) -> ReaderExitReap {
        let outcome = match self.try_wait_child() {
            Ok(Some(status)) => ReaderExitReap::AlreadyExited(status),
            Ok(None) | Err(_) => {
                self.stop_child();
                ReaderExitReap::KilledWhileAlive
            }
        };
        self.state = ServerState::Exited;
        outcome
    }

    fn abort_live_child_after_shutdown_error(&mut self, err: LspError) -> Result<(), LspError> {
        if self.try_wait_child()?.is_some() {
            self.state = ServerState::Exited;
            return if matches!(err, LspError::ServerDisconnected(_)) {
                Err(err)
            } else {
                Ok(())
            };
        }
        self.stop_child();
        self.state = ServerState::Exited;
        Err(err)
    }

    // Used only by the Unix-gated child-spawning test modules.
    #[cfg(all(test, unix))]
    pub(crate) fn suppress_kill_on_drop_for_test(&mut self) {
        self.suppress_kill_on_drop = true;
    }

    // Used only by the Unix-gated child-spawning test modules.
    #[cfg(all(test, unix))]
    pub(crate) fn poison_writer_for_test(&self) {
        self.writer.poison_for_test();
    }

    pub fn state(&self) -> ServerState {
        self.state
    }

    pub fn kind(&self) -> ServerKind {
        self.kind.clone()
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    fn ensure_can_send(&self) -> Result<(), LspError> {
        if self.is_unresponsive() {
            return Err(LspError::ServerNotReady("server not responding".into()));
        }
        if matches!(self.state, ServerState::ShuttingDown | ServerState::Exited) {
            return Err(LspError::ServerNotReady(format!(
                "language server {:?} is not ready (state: {:?})",
                self.kind, self.state
            )));
        }
        Ok(())
    }

    fn lock_pending(&self) -> Result<std::sync::MutexGuard<'_, PendingMap>, LspError> {
        self.pending
            .lock()
            .map_err(|_| io::Error::other("pending response map poisoned").into())
    }

    fn remove_pending(&self, id: &RequestId) {
        if let Ok(mut pending) = self.pending.lock() {
            pending.remove(id);
        }
    }

    pub(super) fn fail_pending_requests(&self) {
        // Dropping the senders wakes blocked callers even if the child has
        // stopped reading and the shutdown handshake cannot finish yet.
        self.pending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clear();
    }
}

#[derive(serde::Serialize)]
struct BorrowedNotification<'a, P> {
    jsonrpc: &'static str,
    method: &'a str,
    params: &'a P,
}

#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
struct FullDidChangeParams<'a> {
    text_document: VersionedDocument<'a>,
    content_changes: [FullText<'a>; 1],
}

#[derive(serde::Serialize)]
struct VersionedDocument<'a> {
    uri: &'a lsp_types::Uri,
    version: i32,
}

#[derive(serde::Serialize)]
struct FullText<'a> {
    text: &'a str,
}

#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
struct DidSaveParams<'a> {
    text_document: SavedDocument<'a>,
    #[serde(skip_serializing_if = "Option::is_none")]
    text: Option<&'a str>,
}

#[derive(serde::Serialize)]
struct SavedDocument<'a> {
    uri: &'a lsp_types::Uri,
}

/// The `textDocument/didChange` message for a whole-document change, the
/// same JSON as the typed `DidChangeTextDocumentParams` produce. The text is
/// serialized once from the borrowed string; the typed params copied the
/// document into the params and again into a JSON value first, for every
/// server the document is open in.
pub(crate) fn full_did_change_message(
    uri: &lsp_types::Uri,
    version: i32,
    text: &str,
) -> Result<String, serde_json::Error> {
    serde_json::to_string(&BorrowedNotification {
        jsonrpc: "2.0",
        method: <lsp_types::notification::DidChangeTextDocument as lsp_types::notification::Notification>::METHOD,
        params: &FullDidChangeParams {
            text_document: VersionedDocument { uri, version },
            content_changes: [FullText { text }],
        },
    })
}

/// The `textDocument/didSave` message, serialized from borrowed text like
/// [`full_did_change_message`].
pub(crate) fn did_save_message(
    uri: &lsp_types::Uri,
    text: Option<&str>,
) -> Result<String, serde_json::Error> {
    serde_json::to_string(&BorrowedNotification {
        jsonrpc: "2.0",
        method: <lsp_types::notification::DidSaveTextDocument as lsp_types::notification::Notification>::METHOD,
        params: &DidSaveParams {
            text_document: SavedDocument { uri },
            text,
        },
    })
}

/// A request written to a language server whose response has not been read
/// yet (see [`LspClient::start_request`]).
pub(crate) struct PendingLspRequest {
    id: RequestId,
    method: &'static str,
    kind: ServerKind,
    rx: crossbeam_channel::Receiver<JsonRpcResponse>,
    pending: Arc<Mutex<PendingMap>>,
    writer: LspWriter,
    received_before_request: u64,
}

enum TimeoutLiveness {
    CheckSilence,
    AllowSilence,
}

impl PendingLspRequest {
    /// Wait up to `timeout` for the response. If the local deadline expires,
    /// remove the pending response handler and notify the server with
    /// `$/cancelRequest` so it can stop work.
    pub(crate) fn wait(self, timeout: Duration) -> Result<Value, LspError> {
        self.wait_until(
            Instant::now() + timeout,
            None,
            TimeoutLiveness::CheckSilence,
        )
    }

    /// Cancel at the deadline without treating a silent background task as a
    /// failed connection. Later requests can still be sent to the server.
    pub(crate) fn wait_for_background_work(self, deadline: Instant) -> Result<Value, LspError> {
        self.wait_until(deadline, None, TimeoutLiveness::AllowSilence)
    }

    fn wait_until(
        self,
        deadline: Instant,
        startup: Option<&InitializeCancellation>,
        liveness: TimeoutLiveness,
    ) -> Result<Value, LspError> {
        let response = loop {
            // Transport cancellation and caller abandonment both signal
            // JobCancellation. Poll it so a slow server cannot leave an abandoned
            // request holding the project's reader lock until its reply deadline.
            if crate::executor::current_job_cancelled() {
                break Err(RecvTimeoutError::Timeout);
            }
            let until = startup
                .and_then(InitializeCancellation::deadline)
                .map_or(deadline, |cancelled| cancelled.min(deadline));
            let remaining = until.saturating_duration_since(Instant::now());
            match self
                .rx
                .recv_timeout(remaining.min(Duration::from_millis(50)))
            {
                Err(RecvTimeoutError::Timeout) if Instant::now() < until => continue,
                response => break response,
            }
        };
        if startup.is_some_and(|s| s.deadline().is_some()) {
            self.remove_pending();
            if matches!(response, Err(RecvTimeoutError::Timeout)) {
                tracing::warn!(
                    server = self.kind.id_str(), reason = "timeout",
                    "language server initialization cancellation got no reply; a shared daemon may remain"
                );
            }
            return Err(LspError::ProjectClosed);
        }
        let response = match response {
            Ok(response) => response,
            Err(RecvTimeoutError::Timeout) => {
                self.remove_pending();
                let notification =
                    Notification::new("$/cancelRequest", Some(json!({ "id": self.id })));
                if matches!(liveness, TimeoutLiveness::CheckSilence)
                    && !crate::executor::current_job_cancelled()
                {
                    self.writer
                        .mark_unresponsive_if_silent(self.received_before_request);
                }
                self.writer
                    .send_best_effort(serde_json::to_string(&notification)?);
                return Err(LspError::Timeout(format!(
                    "timed out waiting for '{}' response from {:?}",
                    self.method, self.kind
                )));
            }
            Err(RecvTimeoutError::Disconnected) => {
                self.remove_pending();
                let message = format!(
                    "language server {:?} disconnected while waiting for '{}'",
                    self.kind, self.method
                );
                return Err(if self.method == "shutdown" {
                    LspError::ServerDisconnected(message)
                } else {
                    LspError::ServerNotReady(message)
                });
            }
        };

        if let Some(error) = response.error {
            return Err(LspError::ServerError {
                code: error.code,
                message: error.message,
            });
        }

        Ok(response.result.unwrap_or(Value::Null))
    }

    fn remove_pending(&self) {
        if let Ok(mut pending) = self.pending.lock() {
            pending.remove(&self.id);
        }
    }
}

impl Drop for LspClient {
    fn drop(&mut self) {
        #[cfg(test)]
        if self.suppress_kill_on_drop {
            // Test-only crash seam: retain the tracked child so the reaper and
            // lifecycle census observe the same orphan signature as a failed
            // client teardown instead of hiding it by untracking first.
            self.child_registry.mark_client_gone(self.child_pid);
            return;
        }
        if self.teardown == TeardownMode::DisconnectOnly {
            if self.state != ServerState::Exited {
                if let Err(err) = self.disconnect_proxy() {
                    tracing::warn!(
                        server = self.kind.id_str(), path = %self.root.display(), error = %err,
                        "language server proxy could not be disconnected during teardown"
                    );
                }
            }
        } else {
            self.stop_child();
        }
        self.child_registry.finish_client(&self.child_process);
    }
}

fn spawn_stderr_drain_thread(
    stderr: std::process::ChildStderr,
    stderr_tail: Arc<Mutex<VecDeque<String>>>,
    stderr_closed: Arc<AtomicBool>,
) {
    thread::spawn(move || {
        let mut reader = BufReader::new(stderr);
        let mut line = String::new();

        loop {
            line.clear();
            match reader.read_line(&mut line) {
                Ok(0) => break,
                Ok(_) => {
                    if let Ok(mut tail) = stderr_tail.lock() {
                        append_stderr_tail(&mut tail, &line);
                    } else {
                        break;
                    }
                }
                Err(_) => break,
            }
        }
        stderr_closed.store(true, Ordering::Release);
    });
}

fn append_stderr_tail(tail: &mut VecDeque<String>, line: &str) {
    if tail.len() == STDERR_TAIL_LINES {
        tail.pop_front();
    }
    tail.push_back(trim_stderr_line(line));
}

fn trim_stderr_line(line: &str) -> String {
    let line = line.trim_end_matches(|ch| ch == '\r' || ch == '\n');
    if line.len() <= STDERR_LINE_BYTES {
        return line.to_string();
    }

    let mut start = line.len() - STDERR_LINE_BYTES;
    while start < line.len() && !line.is_char_boundary(start) {
        start += 1;
    }
    format!("...{}", &line[start..])
}

fn stderr_tail_to_string(tail: &VecDeque<String>) -> String {
    tail.iter()
        .map(String::as_str)
        .collect::<Vec<_>>()
        .join("\n")
}

/// Stop the child and its Unix process group or Windows process tree.
/// For Biome on Windows, stop only the owned child to spare the shared daemon.
///
/// Necessary because some LSP servers ship as npm-installed Node shims that
/// spawn the real binary as a child. Killing only the wrapper PID leaves the
/// real server orphaned to PID 1 and accumulates over time.
fn stop_tracked_child(
    registry: &LspChildRegistry,
    process: &super::child_registry::TrackedProcess,
    child: &mut Child,
) {
    if registry
        .try_wait_client(process, child)
        .ok()
        .flatten()
        .is_some()
    {
        return;
    }
    #[cfg(unix)]
    {
        registry.signal_client(process, false);
        let grace = Instant::now() + crate::process::TERMINATE_GRACE;
        for (deadline, force) in [(grace, false), (grace + SHUTDOWN_TIMEOUT, true)] {
            if force {
                registry.signal_client(process, true);
            }
            loop {
                if registry
                    .try_wait_client(process, child)
                    .ok()
                    .flatten()
                    .is_some()
                {
                    return;
                }
                if Instant::now() >= deadline {
                    break;
                }
                thread::sleep(EXIT_POLL_INTERVAL);
            }
        }
    }
    #[cfg(not(unix))]
    {
        // A Biome transport failure can also land here before normal proxy
        // teardown. Even then, do not follow the process tree to the daemon.
        #[cfg(windows)]
        if process.is_windows_biome() {
            if child.kill().is_ok() {
                let _ = child.wait();
            }
            return;
        }
        crate::process::terminate_process(child);
        let _ = child.wait();
    }
}

#[cfg(all(unix, any(test, feature = "test-support")))]
#[doc(hidden)]
pub fn kill_lsp_child_group(child: &mut Child) {
    let registry = LspChildRegistry::new();
    registry.track(child.id());
    let process = registry.tracked_processes().pop().unwrap();
    stop_tracked_child(&registry, &process, child);
}

fn record_watched_file_registration(
    registrations: &WatchedFileRegistrations,
    method: &str,
    params: Option<&Value>,
) {
    match method {
        "client/registerCapability" => {
            let Some(items) = params
                .and_then(|params| params.get("registrations"))
                .and_then(|registrations| registrations.as_array())
            else {
                return;
            };
            if let Ok(mut guard) = registrations.lock() {
                for item in items {
                    if item.get("method").and_then(Value::as_str)
                        == Some("workspace/didChangeWatchedFiles")
                    {
                        if let Some(id) = item.get("id").and_then(Value::as_str) {
                            let watchers = item
                                .pointer("/registerOptions/watchers")
                                .and_then(Value::as_array)
                                .map(|watchers| {
                                    watchers
                                        .iter()
                                        .filter_map(RegisteredFileWatcher::parse)
                                        .collect::<Vec<_>>()
                                })
                                .unwrap_or_default();
                            log::debug!(
                                "server registered watched files id={id} watchers={:?}",
                                item.pointer("/registerOptions/watchers")
                            );
                            guard.insert(id.to_string(), watchers);
                        }
                    }
                }
            }
        }
        "client/unregisterCapability" => {
            let Some(items) = params
                .and_then(|params| params.get("unregisterations"))
                .and_then(|registrations| registrations.as_array())
            else {
                return;
            };
            if let Ok(mut guard) = registrations.lock() {
                for item in items {
                    if item.get("method").and_then(Value::as_str)
                        == Some("workspace/didChangeWatchedFiles")
                    {
                        if let Some(id) = item.get("id").and_then(Value::as_str) {
                            guard.remove(id);
                        }
                    }
                }
            }
        }
        _ => {}
    }
}

fn workspace_configuration_response(
    kind: &ServerKind,
    root: &Path,
    params: Option<&Value>,
    excluded: Option<&Path>,
) -> Value {
    let items = params
        .and_then(|params| params.get("items"))
        .and_then(Value::as_array);
    let python_path = (kind == &ServerKind::Python)
        .then(|| project_python_path(root))
        .flatten()
        .filter(|path| {
            excluded.is_none_or(|folder| !crate::lsp::server_start::lies_in(path, folder))
        })
        // Lossy on purpose: PathBuf's Serialize rejects non-UTF-8 bytes and a
        // panic here would wedge the reader thread mid-handshake. A lossy
        // interpreter path degrades one exotic workspace instead.
        .map(|path| path.to_string_lossy().into_owned());

    Value::Array(match items {
        Some(items) => items
            .iter()
            .map(|item| {
                if item.get("section").and_then(Value::as_str) == Some("python") {
                    if let Some(path) = &python_path {
                        return json!({ "pythonPath": path });
                    }
                }
                Value::Null
            })
            .collect(),
        None => vec![Value::Null],
    })
}

fn server_request_response(
    kind: &ServerKind,
    root: &Path,
    id: RequestId,
    method: &str,
    params: Option<&Value>,
    excluded: Option<&Path>,
) -> Value {
    let result = match method {
        "workspace/configuration" => workspace_configuration_response(kind, root, params, excluded),
        "workspace/workspaceFolders" => match path_to_uri(root) {
            Ok(uri) => json!([{
                "uri": uri.as_str(),
                "name": root.file_name().and_then(|name| name.to_str()).unwrap_or("workspace")
            }]),
            Err(_) => Value::Null,
        },
        "workspace/applyEdit" => json!({ "applied": false }),
        "window/showDocument" => json!({ "success": false }),
        "client/registerCapability"
        | "client/unregisterCapability"
        | "window/workDoneProgress/create"
        | "workspace/diagnostic/refresh" => Value::Null,
        _ => {
            return json!({ "jsonrpc": "2.0", "id": id,
            "error": { "code": -32601, "message": "Method not found" } })
        }
    };
    json!({ "jsonrpc": "2.0", "id": id, "result": result })
}

fn project_python_path(root: &Path) -> Option<PathBuf> {
    [root.join(".venv"), root.join("venv")]
        .into_iter()
        .find_map(|virtualenv| {
            if cfg!(windows) {
                let candidate = virtualenv.join("Scripts").join("python.exe");
                return candidate.is_file().then_some(candidate);
            }

            ["python", "python3"]
                .into_iter()
                .map(|binary| virtualenv.join("bin").join(binary))
                .find(|candidate| candidate.is_file())
        })
}

/// Parse `ServerDiagnosticCapabilities` from a re-serialized
/// `ServerCapabilities` JSON value.
///
/// LSP 3.17 spec for `diagnosticProvider`:
/// - `capabilities.diagnosticProvider` may be absent (no pull support),
///   `DiagnosticOptions`, or `DiagnosticRegistrationOptions`.
/// - If present:
///   - `interFileDependencies: bool` (we don't currently use this)
///   - `workspaceDiagnostics: bool` → workspace pull support
///   - `identifier?: string` → optional identifier scoping result IDs
///
/// We parse the raw JSON Value defensively: presence of any
/// `diagnosticProvider` value (object or `true`) means the server supports
/// at least `textDocument/diagnostic` pull.
fn parse_diagnostic_capabilities(value: &Value) -> ServerDiagnosticCapabilities {
    let mut caps = ServerDiagnosticCapabilities::default();

    if let Some(provider) = value.get("diagnosticProvider") {
        // diagnosticProvider can be `true` (rare) or an object. Treat both as
        // pull_diagnostics support.
        if provider.is_object() || provider.as_bool() == Some(true) {
            caps.pull_diagnostics = true;
        }

        if let Some(obj) = provider.as_object() {
            if obj
                .get("workspaceDiagnostics")
                .and_then(|v| v.as_bool())
                .unwrap_or(false)
            {
                caps.workspace_diagnostics = true;
            }
            if let Some(identifier) = obj.get("identifier").and_then(|v| v.as_str()) {
                caps.identifier = Some(identifier.to_string());
            }
        }
    }

    caps
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(target_os = "linux")]
    #[test]
    fn spawn_parent_death_error_is_errno_backed_without_boxed_payload() {
        let error = check_spawn_parent(1).unwrap_err();
        assert_eq!(error.raw_os_error(), Some(libc::ESRCH));
        assert!(error.get_ref().is_none());
        assert!(check_spawn_parent(2).is_ok());
    }

    #[test]
    fn node_fs_exception_is_the_short_cause_instead_of_a_source_location() {
        let mut report = ServerExitReport {
            kind: ServerKind::TypeScript(Some("5.9.3".into())),
            root: PathBuf::from("/project"),
            pid: 1,
            phase: ServerPhase::Initialize,
            status: None,
            killed_by_aft: false,
            elapsed: Duration::from_millis(200),
            command: "typescript-language-server --stdio".into(),
            stderr_tail: "node:fs:1410\n  const result = binding.mkdir(\n                         ^\n\nError: EEXIST: file already exists, mkdir '/private/server-tmp/typescript-language-server501'\n    at Object.mkdirSync (node:fs:1410:26)".into(),
        };
        let cause = report.short_cause();
        assert!(
            cause.contains("Error: EEXIST: file already exists, mkdir '/private/server-tmp/"),
            "{cause}"
        );
        assert!(!cause.contains("node:fs:1410"), "{cause}");
        assert!(report.stderr_tail.contains("at Object.mkdirSync"));
        report.stderr_tail = "\n fatal: unable to load SDK\nError: later detail".into();
        assert_eq!(
            report.first_stderr_line().as_deref(),
            Some("fatal: unable to load SDK")
        );
        report.stderr_tail = "node:fs:1410\n  excerpt without an exception".into();
        assert_eq!(report.first_stderr_line().as_deref(), Some("node:fs:1410"));
    }

    #[test]
    fn initialize_succeeds_when_fake_server_is_slow_to_read_stdin() {
        let temp = tempfile::tempdir().unwrap();
        let (event_tx, _event_rx) = crossbeam_channel::unbounded();
        let env = HashMap::from([("AFT_FAKE_LSP_START_DELAY_MS".into(), "1500".into())]);
        let mut client = LspClient::spawn(
            ServerKind::Python,
            temp.path().to_path_buf(),
            &crate::fake_lsp_test_helper::fake_server_binary(),
            &[],
            &env,
            event_tx,
            LspChildRegistry::new(),
        )
        .expect("spawn fake server");
        // A small initialize frame fits in the pipe even when the server is
        // not reading. Use a frame that has to wait for the server to drain it.
        let options = json!({ "padding": "x".repeat(2 * 1024 * 1024) });
        client
            .initialize_with_timeout(temp.path(), Some(options), Duration::from_secs(10))
            .expect("the initialize handshake can wait for stdin to drain");
        assert_eq!(client.state, ServerState::Ready);
    }

    #[test]
    fn shutdown_write_failure_after_fake_server_exits_is_clean() {
        let temp = tempfile::tempdir().unwrap();
        let registry = LspChildRegistry::new();
        let (event_tx, _event_rx) = crossbeam_channel::unbounded();
        let env = HashMap::from([(
            "AFT_FAKE_LSP_EXIT_AFTER_SHUTDOWN_RESPONSE".to_string(),
            "1".to_string(),
        )]);
        let mut client = LspClient::spawn(
            ServerKind::Biome,
            temp.path().to_path_buf(),
            &crate::fake_lsp_test_helper::fake_server_binary(),
            &[],
            &env,
            event_tx,
            registry.clone(),
        )
        .expect("spawn fake server");
        let pid = client.child_pid();
        client
            .send_request_with_timeout::<lsp_types::request::Shutdown>((), Duration::from_secs(30))
            .expect("fake server answered shutdown");
        client
            .wait_for_exit(Duration::from_secs(30))
            .expect("fake server exited");
        let error = LspError::Io(std::io::Error::from(std::io::ErrorKind::BrokenPipe));
        assert!(client.abort_live_child_after_shutdown_error(error).is_ok());
        assert!(!registry.pids().contains(&pid));
        assert!(!aft_base::process_identity::is_process_alive(pid));
    }

    #[test]
    fn rust_capacity_refusal_reports_cap_and_current_count() {
        let capacity = Arc::new(RustAnalyzerCapacity {
            active: Mutex::new(0),
            slot_released: std::sync::Condvar::new(),
            refusals: AtomicU64::new(0),
        });
        let admission = WorkerAnalyzerAdmission {
            root: WorkerAnalyzerRoot::default(),
            project_limit: 1,
            process_limit: 1,
        };
        let permit = capacity.acquire(&admission).unwrap();
        assert_eq!(capacity.refusals.load(Ordering::Relaxed), 0);
        let error = capacity.acquire(&admission).err().unwrap();
        let refused = error
            .get_ref()
            .unwrap()
            .downcast_ref::<RustAnalyzerCapacityExhausted>()
            .unwrap();
        assert_eq!(refused.cap, 1);
        assert_eq!(refused.current, 1);
        assert!(error.to_string().contains("cap=1 reached (current=1)"));
        assert_eq!(capacity.refusals.load(Ordering::Relaxed), 1);
        assert!(capacity.acquire(&admission).is_err());
        assert_eq!(capacity.refusals.load(Ordering::Relaxed), 2);
        drop(permit);
        let next = capacity.acquire(&admission).unwrap();
        assert_eq!(capacity.refusals.load(Ordering::Relaxed), 2);
        drop(next);
    }

    #[test]
    fn worker_rust_analyzers_project_limit_does_not_spend_peer_budget() {
        let capacity = Arc::new(RustAnalyzerCapacity {
            active: Mutex::new(0),
            slot_released: std::sync::Condvar::new(),
            refusals: AtomicU64::new(0),
        });
        let project = WorkerAnalyzerAdmission {
            root: WorkerAnalyzerRoot::default(),
            project_limit: 1,
            process_limit: 3,
        };
        let peer = WorkerAnalyzerAdmission {
            root: WorkerAnalyzerRoot::default(),
            project_limit: 3,
            process_limit: 3,
        };
        let first = capacity.acquire(&project).unwrap();
        let refusal = capacity.try_acquire(&project).err().unwrap();
        assert!(refusal.project_limited);
        assert_eq!((refusal.cap, refusal.current), (1, 1));
        let _peers = [
            capacity.acquire(&peer).unwrap(),
            capacity.acquire(&peer).unwrap(),
        ];
        let refusal = capacity.try_acquire(&peer).err().unwrap();
        assert!(!refusal.project_limited);
        assert_eq!((refusal.cap, refusal.current), (3, 3));
        drop(first);
        assert!(capacity.acquire(&project).is_ok());
    }

    #[test]
    fn server_instance_allocator_preserves_the_exhaustion_boundary() {
        let counter = AtomicU64::new(u64::MAX - 1);
        assert_eq!(
            ServerInstanceId::allocate(&counter),
            ServerInstanceId(u64::MAX - 1)
        );
        assert_eq!(counter.load(Ordering::Relaxed), u64::MAX);
        assert!(std::panic::catch_unwind(|| ServerInstanceId::allocate(&counter)).is_err());
        assert_eq!(
            counter.load(Ordering::Relaxed),
            u64::MAX,
            "exhausted ids must never wrap or be reused"
        );
    }

    #[test]
    fn analysis_progress_end_before_publication_cannot_certify_the_report() {
        use crate::lsp::analysis_progress::Transition::*;
        let file = PathBuf::from("checked.py");
        let mut progress = WorkDoneAnalysis::default();
        progress.record("old".into(), Begin, 0);
        progress.opened(file.clone());
        progress.record("old".into(), End, 1);
        progress.published(&file, 2, Some(Instant::now()));
        assert!(!progress.certifies(&file, 2, Some(Instant::now())));
        progress.record("new".into(), Begin, 2);
        progress.record("new".into(), End, 2);
        assert!(progress.certifies(&file, 2, Some(Instant::now())));
        assert_eq!(progress.authority(), "work_done_progress");
    }

    #[test]
    fn analysis_progress_nested_tokens_and_no_progress_fallback_are_distinct() {
        use crate::lsp::analysis_progress::Transition::*;
        let file = PathBuf::from("checked.py");
        let mut progress = WorkDoneAnalysis::default();
        progress.opened(file.clone());
        let opened_at = Instant::now() - WorkDoneAnalysis::GRACE;
        progress.opens.get_mut(&file).unwrap().opened_at = opened_at;
        progress.published(&file, 1, Some(opened_at));
        assert_eq!(progress.authority(), "first_publish_no_analysis_progress");
        progress.record("outer".into(), Begin, 0);
        progress.record("inner".into(), Begin, 0);
        progress.record("inner".into(), End, 1);
        assert!(progress.pending());
        progress.record("outer".into(), End, 1);
        assert!(!progress.pending());
        progress.opened(file.clone());
        progress.opens.get_mut(&file).unwrap().opened_at = Instant::now() - WorkDoneAnalysis::GRACE;
        progress.record("next".into(), Announce, 0);
        assert_eq!(progress.authority(), "analysis_progress_pending");
    }

    #[test]
    fn analysis_progress_waits_through_grace_for_a_late_publication() {
        let file = std::path::PathBuf::from("checked.py");
        let mut progress = WorkDoneAnalysis::default();
        progress.opened(file.clone());
        let opened_at = Instant::now() - WorkDoneAnalysis::GRACE;
        progress.opens.get_mut(&file).unwrap().opened_at = opened_at;
        assert!(!progress.pending(), "no report was published");

        let recent = Some(Instant::now());
        progress.published(&file, 1, recent);
        assert!(!progress.certifies(&file, 1, recent));
        assert!(progress.pending(), "the publication grace has not passed");

        progress.published(&file, 1, Some(opened_at));
        assert!(!progress.pending(), "the report has now settled");
    }

    #[test]
    fn analysis_progress_short_run_requires_its_own_post_open_publication() {
        use crate::lsp::analysis_progress::Transition::*;
        let file = PathBuf::from("small.py");
        let mut progress = WorkDoneAnalysis::default();
        progress.record("warmup".into(), Begin, 0);
        progress.record("warmup".into(), End, 1);
        progress.opened(file.clone());
        progress.opens.get_mut(&file).unwrap().opened_at = Instant::now() - WorkDoneAnalysis::GRACE;
        assert!(
            !progress.pending(),
            "an unanswered open must not poison the producer forever"
        );
        let published_at = Some(Instant::now() - WorkDoneAnalysis::GRACE);
        assert!(
            !progress.certifies(&file, 2, published_at),
            "no report exists for this open"
        );
        progress.published(&PathBuf::from("other.py"), 2, published_at);
        assert!(
            !progress.certifies(&file, 2, published_at),
            "another file cannot settle the open"
        );
        progress.published(&file, 3, published_at);
        assert!(progress.certifies(&file, 3, published_at));
        progress.certified(true);
        assert_eq!(progress.authority(), "post_input_publish_no_analysis_run");
        progress.record("recheck".into(), Begin, 3);
        assert!(!progress.certifies(&file, 3, published_at));
        progress.record("recheck".into(), End, 3);
        assert!(progress.certifies(&file, 3, published_at));
    }

    #[test]
    fn analysis_progress_short_batch_can_update_a_dependent_file() {
        use crate::lsp::analysis_progress::Transition::*;
        let first = PathBuf::from("consumer.py");
        let second = PathBuf::from("dependency.py");
        let mut progress = WorkDoneAnalysis::default();
        progress.opened(first.clone());
        progress.published(&first, 1, Some(Instant::now()));
        progress.record("warmup".into(), Begin, 1);
        progress.record("warmup".into(), End, 1);
        progress.opened(second.clone());
        let old = Instant::now() - WorkDoneAnalysis::GRACE - Duration::from_secs(1);
        progress.latest_input.as_mut().unwrap().at = old;
        progress.opens.get_mut(&second).unwrap().opened_at = old;
        let at = Some(old + Duration::from_millis(1));
        progress.published(&first, 2, at);
        progress.published(&second, 3, at);
        assert!(progress.certifies(&first, 2, at));
        assert!(progress.certifies(&second, 3, at));
        assert!(
            !progress.certifies(&first, 3, at),
            "another file's epoch cannot settle the consumer"
        );
        progress.record("next".into(), Announce, 0);
        assert!(
            !progress.certifies(&first, 2, at),
            "a promised run cannot fall back after the grace"
        );
        progress.record("next".into(), Begin, 3);
        progress.record("next".into(), End, 3);
        assert!(progress.certifies(&first, 2, at));
    }
    // Only the Unix-gated reap tests below spawn real children and name paths.
    #[cfg(unix)]
    use std::collections::HashMap;
    use std::io::{BufReader, Cursor};
    #[cfg(unix)]
    use std::path::{Path, PathBuf};

    #[test]
    fn server_requests_receive_protocol_specific_responses() {
        let root = tempfile::tempdir().unwrap();
        let response = |method| {
            server_request_response(
                &ServerKind::Rust,
                root.path(),
                RequestId::Int(42),
                method,
                None,
                None,
            )
        };
        let folders = response("workspace/workspaceFolders");
        assert_eq!(
            folders["result"][0]["uri"],
            path_to_uri(root.path()).unwrap().as_str()
        );
        assert_eq!(
            response("workspace/applyEdit")["result"],
            json!({"applied": false})
        );
        assert_eq!(
            response("window/showDocument")["result"],
            json!({"success": false})
        );
        for method in [
            "client/registerCapability",
            "client/unregisterCapability",
            "window/workDoneProgress/create",
            "workspace/diagnostic/refresh",
        ] {
            let response = response(method);
            assert_eq!(response["result"], Value::Null);
            assert!(response.get("error").is_none());
        }
        let unknown = response("test/unsupported");
        assert_eq!(unknown["id"], 42);
        assert_eq!(unknown["error"]["code"], -32601);
        assert!(unknown.get("result").is_none());
    }

    #[test]
    fn parse_caps_no_diagnostic_provider() {
        let value = json!({});
        let caps = parse_diagnostic_capabilities(&value);
        assert!(!caps.pull_diagnostics);
        assert!(!caps.workspace_diagnostics);
        assert!(caps.identifier.is_none());
    }

    #[test]
    fn parse_caps_basic_pull_only() {
        let value = json!({
            "diagnosticProvider": {
                "interFileDependencies": false,
                "workspaceDiagnostics": false
            }
        });
        let caps = parse_diagnostic_capabilities(&value);
        assert!(caps.pull_diagnostics);
        assert!(!caps.workspace_diagnostics);
    }

    #[test]
    fn parse_caps_full_pull_with_workspace() {
        let value = json!({
            "diagnosticProvider": {
                "interFileDependencies": true,
                "workspaceDiagnostics": true,
                "identifier": "rust-analyzer"
            }
        });
        let caps = parse_diagnostic_capabilities(&value);
        assert!(caps.pull_diagnostics);
        assert!(caps.workspace_diagnostics);
        assert_eq!(caps.identifier.as_deref(), Some("rust-analyzer"));
    }

    #[test]
    fn parse_caps_provider_as_bare_true() {
        // LSP 3.17 allows DiagnosticOptions OR boolean — treat true as pull_diagnostics
        let value = json!({
            "diagnosticProvider": true
        });
        let caps = parse_diagnostic_capabilities(&value);
        assert!(caps.pull_diagnostics);
        assert!(!caps.workspace_diagnostics);
    }

    #[test]
    fn borrowed_document_messages_match_the_typed_notifications() {
        use lsp_types::notification::{
            DidChangeTextDocument, DidSaveTextDocument, Notification as _,
        };
        let uri: lsp_types::Uri = "file:///work/src/main.rs".parse().expect("uri");
        let text = "fn main() {\n    println!(\"\\u{1F600} \\t\");\n}\n";
        let typed = |method: &str, params: serde_json::Value| {
            serde_json::to_value(crate::lsp::jsonrpc::Notification::new(method, Some(params)))
                .expect("typed notification")
        };
        let change = typed(
            DidChangeTextDocument::METHOD,
            serde_json::to_value(lsp_types::DidChangeTextDocumentParams {
                text_document: lsp_types::VersionedTextDocumentIdentifier::new(uri.clone(), 7),
                content_changes: vec![lsp_types::TextDocumentContentChangeEvent {
                    range: None,
                    range_length: None,
                    text: text.to_string(),
                }],
            })
            .expect("change params"),
        );
        let borrowed: serde_json::Value =
            serde_json::from_str(&full_did_change_message(&uri, 7, text).expect("message"))
                .expect("borrowed change parses");
        assert_eq!(borrowed, change);

        for with_text in [Some(text), None] {
            let save = typed(
                DidSaveTextDocument::METHOD,
                serde_json::to_value(lsp_types::DidSaveTextDocumentParams {
                    text_document: lsp_types::TextDocumentIdentifier::new(uri.clone()),
                    text: with_text.map(str::to_string),
                })
                .expect("save params"),
            );
            let borrowed: serde_json::Value =
                serde_json::from_str(&did_save_message(&uri, with_text).expect("message"))
                    .expect("borrowed save parses");
            assert_eq!(borrowed, save);
        }
    }

    #[test]
    fn server_capability_state_excludes_client_refresh_support() {
        let value = json!({
            "workspace": {
                "diagnostic": {
                    "refreshSupport": true
                }
            }
        });
        let caps = parse_diagnostic_capabilities(&value);
        // refreshSupport belongs to the client, not to server capability state.
        assert!(!format!("{caps:?}").contains("refresh_support"));
        // No diagnosticProvider → pull still false
        assert!(!caps.pull_diagnostics);
    }

    #[test]
    fn pyright_configuration_uses_workspace_virtualenv_interpreter() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let python = if cfg!(windows) {
            root.join(".venv").join("Scripts").join("python.exe")
        } else {
            root.join(".venv").join("bin").join("python")
        };
        std::fs::create_dir_all(python.parent().unwrap()).unwrap();
        std::fs::write(&python, []).unwrap();
        let params = json!({
            "items": [
                { "section": "python" },
                { "section": "pyright" }
            ]
        });

        let response =
            workspace_configuration_response(&ServerKind::Python, root, Some(&params), None);

        assert_eq!(response[0]["pythonPath"], python.display().to_string());
        assert!(response[1].is_null());
    }

    #[test]
    fn ty_configuration_does_not_receive_pyright_interpreter_settings() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let python = if cfg!(windows) {
            root.join(".venv").join("Scripts").join("python.exe")
        } else {
            root.join(".venv").join("bin").join("python")
        };
        std::fs::create_dir_all(python.parent().unwrap()).unwrap();
        std::fs::write(python, []).unwrap();
        let params = json!({ "items": [{ "section": "python" }] });

        let response = workspace_configuration_response(&ServerKind::Ty, root, Some(&params), None);

        assert!(response[0].is_null());
    }

    #[test]
    fn eof_read_maps_to_eof_reason() {
        let mut reader = BufReader::new(Cursor::new([]));
        let result = transport::read_message(&mut reader);
        assert!(matches!(result, Ok(None)));
        assert_eq!(
            ServerExitReason::from_read_result(result),
            ServerExitReason::Eof
        );
    }

    #[test]
    fn malformed_frame_maps_to_read_error_reason() {
        let mut reader = BufReader::new(Cursor::new(b"Content-Length: 3\r\n\r\n{{{"));
        let result = transport::read_message(&mut reader);
        assert!(result.is_err());
        match ServerExitReason::from_read_result(result) {
            ServerExitReason::ReadError(message) => assert!(
                !message.is_empty(),
                "ReadError must carry the concrete framing error"
            ),
            other => panic!("expected ReadError, got {other:?}"),
        }
    }

    #[cfg(unix)]
    fn spawn_long_lived_client(
        script: &str,
        event_tx: Sender<LspEvent>,
        registry: LspChildRegistry,
        root: PathBuf,
    ) -> LspClient {
        LspClient::spawn(
            ServerKind::TypeScript(None),
            root,
            Path::new("sh"),
            &["-c".to_string(), script.to_string()],
            &HashMap::new(),
            event_tx,
            registry,
        )
        .expect("spawn long-lived LSP stand-in")
    }

    #[cfg(unix)]
    #[test]
    fn lsp_shutdown_and_exit_wire_messages_omit_params() {
        let tmp = tempfile::tempdir().unwrap();
        let script = tmp.path().join("server.py");
        let capture = tmp.path().join("messages.json");
        std::fs::write(
            &script,
            r#"
import json, sys
def read_message():
    headers = {}
    while True:
        line = sys.stdin.buffer.readline()
        if line == b'\r\n': break
        name, value = line.decode().split(':', 1)
        headers[name.lower()] = value.strip()
    return json.loads(sys.stdin.buffer.read(int(headers['content-length'])))
shutdown = read_message()
response = json.dumps({'jsonrpc': '2.0', 'id': shutdown['id'], 'result': None}).encode()
sys.stdout.buffer.write(b'Content-Length: %d\r\n\r\n' % len(response) + response)
sys.stdout.buffer.flush()
exit_message = read_message()
with open(sys.argv[1], 'w') as output:
    json.dump([shutdown, exit_message], output)
"#,
        )
        .unwrap();
        let (tx, _rx) = crossbeam_channel::unbounded();
        let mut client = LspClient::spawn(
            ServerKind::TypeScript(None),
            tmp.path().to_path_buf(),
            Path::new("python3"),
            &[
                script.to_string_lossy().into_owned(),
                capture.to_string_lossy().into_owned(),
            ],
            &HashMap::new(),
            tx,
            LspChildRegistry::new(),
        )
        .unwrap();
        client.shutdown().unwrap();
        let messages: Value = serde_json::from_slice(&std::fs::read(capture).unwrap()).unwrap();
        assert_eq!(messages[0]["method"], "shutdown");
        assert!(messages[0].get("id").is_some());
        assert!(messages[0].get("params").is_none(), "{}", messages[0]);
        assert_eq!(messages[1]["method"], "exit");
        assert!(messages[1].get("id").is_none());
        assert!(messages[1].get("params").is_none(), "{}", messages[1]);
    }

    #[cfg(unix)]
    #[test]
    fn completed_check_authority_requires_a_begin_after_the_latest_load_and_save() {
        let (tx, _rx) = crossbeam_channel::unbounded();
        let tmp = tempfile::tempdir().unwrap();
        let mut client = spawn_long_lived_client(
            "exec sleep 60",
            tx,
            LspChildRegistry::new(),
            tmp.path().to_path_buf(),
        );
        client.kind = ServerKind::Rust;
        client.rust_analyzer_quiescent = true;
        client.rust_checks_on_save = true;
        assert_eq!(
            client.rust_check_state(Instant::now(), Duration::ZERO),
            RustCheckState::Current
        );
        assert!(!client.rust_check_completed_current(Instant::now(), Duration::ZERO));
        client.record_rust_progress("rust-analyzer/flycheck/0", "end", None, None);
        assert!(!client.rust_check_completed_current(Instant::now(), Duration::ZERO));
        client.rust_check_begins_read.store(1, Ordering::SeqCst);
        client.record_rust_progress(
            "rust-analyzer/flycheck/0",
            "begin",
            Some("cargo check"),
            None,
        );
        assert!(!client.rust_check_completed_current(Instant::now(), Duration::ZERO));
        client.record_rust_progress("rust-analyzer/flycheck/0", "end", None, None);
        assert!(!client.rust_check_completed_current(Instant::now(), Duration::ZERO));
        client.complete_rust_check_barrier_for_test();
        assert!(client.rust_check_completed_current(Instant::now(), Duration::ZERO));
        assert!(!client.rust_check_completed_current(Instant::now(), Duration::from_secs(1)));

        // A begin read before the save must not become its authority merely
        // because the event channel is drained after sending the save.
        let uri = "file:///test/lib.rs".parse().unwrap();
        client.rust_check_begins_read.store(2, Ordering::SeqCst);
        client.record_save_sent(&uri);
        client.record_rust_progress(
            "rust-analyzer/flycheck/1",
            "begin",
            Some("cargo check"),
            None,
        );
        client.record_rust_progress("rust-analyzer/flycheck/1", "end", None, None);
        client.complete_rust_check_barrier_for_test();
        assert!(!client.rust_check_completed_current(Instant::now(), Duration::ZERO));
        client.rust_check_begins_read.store(3, Ordering::SeqCst);
        client.record_rust_progress(
            "rust-analyzer/flycheck/2",
            "begin",
            Some("cargo check"),
            None,
        );
        client.record_rust_progress("rust-analyzer/flycheck/2", "end", None, None);
        client.complete_rust_check_barrier_for_test();
        assert!(client.rust_check_completed_current(Instant::now(), Duration::ZERO));

        // Reloading the workspace requires a check begun after the reload;
        // an earlier completed check no longer certifies the new manifests.
        client.rust_check_begins_read.store(4, Ordering::SeqCst);
        let previous = client.begin_rust_workspace_reload(SystemTime::now());
        client.set_rust_analyzer_quiescent(true);
        client.record_rust_progress(
            "rust-analyzer/flycheck/3",
            "begin",
            Some("cargo check"),
            None,
        );
        client.record_rust_progress("rust-analyzer/flycheck/3", "end", None, None);
        client.complete_rust_check_barrier_for_test();
        assert!(!client.rust_check_completed_current(Instant::now(), Duration::ZERO));
        client.restore_rust_workspace_state(previous);
        assert!(client.rust_check_completed_current(Instant::now(), Duration::ZERO));
        client.begin_rust_workspace_reload(SystemTime::now());
        client.set_rust_analyzer_quiescent(true);
        client.rust_check_begins_read.store(5, Ordering::SeqCst);
        client.record_rust_progress(
            "rust-analyzer/flycheck/4",
            "begin",
            Some("cargo check"),
            None,
        );
        client.record_rust_progress("rust-analyzer/flycheck/4", "end", None, None);
        client.complete_rust_check_barrier_for_test();
        assert!(client.rust_check_completed_current(Instant::now(), Duration::ZERO));
    }

    /// A reload rejected after its server was replaced at the same key must
    /// not put the old instance's saved state (quiescent, no check owed) on
    /// the replacement, which has not run a check yet.
    #[cfg(unix)]
    #[test]
    fn rejected_reload_state_from_another_instance_is_not_restored() {
        let tmp = tempfile::tempdir().unwrap();
        let spawn = || {
            let (tx, _rx) = crossbeam_channel::unbounded();
            let mut client = spawn_long_lived_client(
                "exec sleep 60",
                tx,
                LspChildRegistry::new(),
                tmp.path().to_path_buf(),
            );
            client.kind = ServerKind::Rust;
            client
        };
        let mut old = spawn();
        let mut replacement = spawn();
        assert_ne!(old.instance, replacement.instance);
        // The replacement has not reported quiescence yet.
        replacement.rust_analyzer_quiescent = false;
        old.rust_analyzer_quiescent = true;
        let previous = old.begin_rust_workspace_reload(SystemTime::now());
        replacement.restore_rust_workspace_state(previous);
        assert!(!replacement.rust_analyzer_quiescent);
        // Control: the instance that saved the state gets it back.
        old.rust_analyzer_quiescent = true;
        let previous = old.begin_rust_workspace_reload(SystemTime::now());
        assert!(!old.rust_analyzer_quiescent);
        old.restore_rust_workspace_state(previous);
        assert!(old.rust_analyzer_quiescent);
    }

    /// Every event drain advances the barrier; a request already queued must
    /// stay pending until its reply, not read as current.
    #[cfg(unix)]
    #[test]
    fn advancing_a_queued_check_barrier_keeps_it_pending() {
        let (tx, _rx) = crossbeam_channel::unbounded();
        let tmp = tempfile::tempdir().unwrap();
        let mut client = spawn_long_lived_client(
            "exec sleep 60",
            tx,
            LspChildRegistry::new(),
            tmp.path().to_path_buf(),
        );
        client.kind = ServerKind::Rust;
        client.rust_analyzer_quiescent = true;
        client.rust_check_begins_read.store(1, Ordering::SeqCst);
        client.record_rust_progress(
            "rust-analyzer/flycheck/0",
            "begin",
            Some("cargo check"),
            None,
        );
        client.record_rust_progress("rust-analyzer/flycheck/0", "end", None, None);
        assert!(matches!(
            client.rust_check_barrier,
            Some(RustCheckBarrier::Pending { .. })
        ));
        client.advance_rust_check_barrier(Instant::now());
        assert!(matches!(
            client.rust_check_barrier,
            Some(RustCheckBarrier::Pending { .. })
        ));
        assert_eq!(
            client.rust_check_state(Instant::now(), Duration::ZERO),
            RustCheckState::Running
        );
    }

    /// The status request after END is offered to the writer without
    /// waiting. While the writer's one slot is taken (here by a frame queued
    /// behind a write to a server that is not reading), handling END must not
    /// block for the bounded enqueue, fail the barrier, or mark the server
    /// unresponsive; the request stays unsent until its reply deadline.
    #[cfg(unix)]
    #[test]
    fn full_writer_slot_leaves_the_check_barrier_unsent_without_marking_the_server() {
        let (tx, _rx) = crossbeam_channel::unbounded();
        let tmp = tempfile::tempdir().unwrap();
        let mut client = spawn_long_lived_client(
            "exec sleep 60",
            tx,
            LspChildRegistry::new(),
            tmp.path().to_path_buf(),
        );
        client.kind = ServerKind::Rust;
        client.rust_analyzer_quiescent = true;
        // The child never reads stdin: the writer thread blocks on a frame
        // larger than the pipe buffer, and the next frame takes the slot.
        client
            .writer
            .try_enqueue("x".repeat(1 << 20))
            .expect("the writer slot starts free");
        let deadline = Instant::now() + Duration::from_secs(5);
        while client.writer.try_enqueue("{}".into()).is_err() {
            assert!(
                Instant::now() < deadline,
                "the writer never took the large frame"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
        client.rust_check_begins_read.store(1, Ordering::SeqCst);
        client.record_rust_progress(
            "rust-analyzer/flycheck/0",
            "begin",
            Some("cargo check"),
            None,
        );
        let started = Instant::now();
        assert!(client.record_rust_progress("rust-analyzer/flycheck/0", "end", None, None));
        assert!(
            started.elapsed() < Duration::from_millis(200),
            "END waited {:?} for the writer",
            started.elapsed()
        );
        assert!(matches!(
            client.rust_check_barrier,
            Some(RustCheckBarrier::Unsent { .. })
        ));
        assert!(
            !client.is_unresponsive(),
            "a taken writer slot is not a silent server"
        );
        client.advance_rust_check_barrier(Instant::now());
        assert_eq!(
            client.rust_check_state(Instant::now(), Duration::ZERO),
            RustCheckState::Running
        );
        let after_deadline = Instant::now() + INTERACTIVE_REQUEST_TIMEOUT;
        client.advance_rust_check_barrier(after_deadline);
        assert_eq!(
            client.rust_check_state(after_deadline, Duration::ZERO),
            RustCheckState::Unreported
        );
        assert!(!client.is_unresponsive());
    }

    /// rust-analyzer sends the same unlabelled END when a save or
    /// `runFlycheck` restarts (and so cancels) the running check as when the
    /// check finishes, and sends no BEGIN if the replacement fails to start.
    /// An END for a run that began before AFT's latest check input cannot
    /// certify that input: the check stays owed, with no barrier and no
    /// completed check, until a run that began afterwards ends.
    #[cfg(unix)]
    #[test]
    fn unlabelled_end_after_a_mid_check_input_does_not_certify_the_check() {
        let (tx, _rx) = crossbeam_channel::unbounded();
        let tmp = tempfile::tempdir().unwrap();
        let mut client = spawn_long_lived_client(
            "exec sleep 60",
            tx,
            LspChildRegistry::new(),
            tmp.path().to_path_buf(),
        );
        client.kind = ServerKind::Rust;
        client.rust_analyzer_quiescent = true;
        client.rust_checks_on_save = true;
        client.rust_checks_on_load = true;
        let uri: lsp_types::Uri = "file:///test/lib.rs".parse().unwrap();
        let begin = |client: &mut LspClient, ordinal: u64| {
            client
                .rust_check_begins_read
                .store(ordinal, Ordering::SeqCst);
            client.record_rust_progress(
                "rust-analyzer/flycheck/0",
                "begin",
                Some("cargo check"),
                None,
            );
        };
        let end = |client: &mut LspClient| {
            assert!(client.record_rust_progress("rust-analyzer/flycheck/0", "end", None, None));
        };
        let uncertified = |client: &LspClient, label: &str| {
            assert!(
                client.rust_check_barrier.is_none(),
                "{label}: barrier started"
            );
            assert_eq!(client.rust_completed_check_begin, None, "{label}");
            assert_eq!(
                client.rust_check_state(Instant::now(), Duration::ZERO),
                RustCheckState::Running,
                "{label}"
            );
            let later = Instant::now() + Duration::from_secs(60);
            assert_ne!(
                client.rust_check_state(later, Duration::ZERO),
                RustCheckState::Current,
                "{label}: an owed check that never begins must not read as current"
            );
        };

        // A save sent while the run is in progress.
        begin(&mut client, 1);
        client.send_did_save_borrowed(&uri, None).unwrap();
        client.record_save_sent(&uri);
        end(&mut client);
        uncertified(&client, "save");
        begin(&mut client, 2);
        end(&mut client);
        assert!(!client.rust_check_completed_current(Instant::now(), Duration::ZERO));
        client.complete_rust_check_barrier_for_test();
        assert!(client.rust_check_completed_current(Instant::now(), Duration::ZERO));

        // A document change with no save owed: nothing else keeps the check owed.
        client.rust_completed_check_begin = None;
        begin(&mut client, 3);
        client
            .send_full_did_change(&uri, 2, "pub fn changed() {}\n")
            .unwrap();
        end(&mut client);
        uncertified(&client, "change");
        assert!(
            matches!(
                client
                    .rearm_unreported_rust_check(Instant::now() + Duration::from_secs(60), || None),
                Some(RustCheckRetryTarget::Workspace)
            ),
            "an owed check that never begins is asked for again"
        );
        begin(&mut client, 4);
        end(&mut client);
        client.complete_rust_check_barrier_for_test();
        assert!(client.rust_check_completed_current(Instant::now(), Duration::ZERO));

        // runFlycheck sent while a BEGIN read before it is still undrained.
        client.rust_completed_check_begin = None;
        client.rust_check_begins_read.store(5, Ordering::SeqCst);
        let received = client.writer.note_received();
        client
            .rust_check_begin_receipts
            .lock()
            .unwrap()
            .insert(received, (5, SystemTime::now()));
        client
            .send_notification::<RustAnalyzerRunFlycheck>(json!({ "textDocument": null }))
            .unwrap();
        client.record_rust_progress(
            "rust-analyzer/flycheck/0",
            "begin",
            Some("cargo check"),
            Some(received),
        );
        end(&mut client);
        uncertified(&client, "runFlycheck");

        // An END whose message names a cancel never certifies.
        begin(&mut client, 6);
        assert!(client.record_rust_progress_with_message(
            "rust-analyzer/flycheck/0",
            "end",
            None,
            None,
            Some("cancelled"),
        ));
        uncertified(&client, "cancel message");
    }

    #[cfg(unix)]
    #[test]
    fn rust_package_check_retry_requires_a_document() {
        let (tx, _rx) = crossbeam_channel::unbounded();
        let tmp = tempfile::tempdir().unwrap();
        let mut client = spawn_long_lived_client(
            "exec sleep 60",
            tx,
            LspChildRegistry::new(),
            tmp.path().to_path_buf(),
        );
        client.kind = ServerKind::Rust;
        client.rust_analyzer_quiescent = true;
        client.rust_checks_on_save = true;
        client.rust_check_barrier = Some(RustCheckBarrier::Failed);
        let now = Instant::now();
        assert!(client.rearm_unreported_rust_check(now, || None).is_none());
        assert_eq!(
            client.rust_check_state(now, Duration::ZERO),
            RustCheckState::Unreported
        );
        let uri: lsp_types::Uri = "file:///test/lib.rs".parse().unwrap();
        assert!(matches!(
            client.rearm_unreported_rust_check(now, || Some(uri.clone())),
            Some(RustCheckRetryTarget::Document(target)) if target == uri
        ));
        assert_eq!(
            client.rust_check_state(now, Duration::ZERO),
            RustCheckState::Running
        );
    }

    #[cfg(unix)]
    #[test]
    fn reader_recovers_after_consumed_invalid_bodies() {
        let (tx, rx) = crossbeam_channel::unbounded();
        let tmp = tempfile::tempdir().unwrap();
        let mut frames = Vec::new();
        for body in [
            "{{{",
            r#"{"jsonrpc":"2.0","id":null,"error":{"code":-32700,"message":"parse error"}}"#,
            r#"{"jsonrpc":"2.0","id":1.5,"result":null}"#,
            r#"{"jsonrpc":"2.0","method":"test/recovered","params":{}}"#,
        ] {
            transport::write_message(&mut frames, body).unwrap();
        }
        let script = format!(
            "printf '%s' '{}'; exec sleep 60",
            String::from_utf8(frames).unwrap()
        );
        let client = spawn_long_lived_client(
            &script,
            tx,
            LspChildRegistry::new(),
            tmp.path().to_path_buf(),
        );
        let event = rx.recv_timeout(Duration::from_secs(30)).unwrap();
        assert!(
            matches!(event, LspEvent::Notification { method, .. } if method == "test/recovered"),
            "consumed parse errors must not terminate the reader"
        );
        drop(client);
    }

    #[cfg(unix)]
    #[test]
    fn request_timeout_preserves_responsiveness_after_traffic() {
        let (tx, _rx) = crossbeam_channel::unbounded();
        let tmp = tempfile::tempdir().unwrap();
        let mut client = spawn_long_lived_client(
            "exec sleep 60",
            tx,
            LspChildRegistry::new(),
            tmp.path().to_path_buf(),
        );
        client.state = ServerState::Ready;
        let request = client.start_request_value("test/pending", ()).unwrap();
        client.writer.note_received();
        assert!(matches!(
            request.wait(Duration::ZERO),
            Err(LspError::Timeout(_))
        ));
        assert!(
            !client.writer.is_unresponsive(),
            "traffic during a request is not silence"
        );
        assert!(client.pending.lock().unwrap().is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn request_timeout_marks_a_silent_server_unresponsive() {
        let (tx, _rx) = crossbeam_channel::unbounded();
        let tmp = tempfile::tempdir().unwrap();
        let mut client = spawn_long_lived_client(
            "exec sleep 60",
            tx,
            LspChildRegistry::new(),
            tmp.path().to_path_buf(),
        );
        client.state = ServerState::Ready;
        let request = client.start_request_value("test/pending", ()).unwrap();
        assert!(matches!(
            request.wait(Duration::ZERO),
            Err(LspError::Timeout(_))
        ));
        assert!(client.writer.is_unresponsive());
        client.writer.note_received();
        assert!(!client.writer.is_unresponsive());
    }

    #[cfg(unix)]
    #[test]
    fn reader_emits_read_error_for_malformed_frame() {
        let (tx, rx) = crossbeam_channel::unbounded();
        let registry = LspChildRegistry::new();
        let tmp = tempfile::tempdir().unwrap();
        let client = spawn_long_lived_client(
            "printf 'Content-Length: invalid\r\n\r\n'; exec sleep 60",
            tx,
            registry,
            tmp.path().to_path_buf(),
        );
        let event = rx
            .recv_timeout(Duration::from_secs(30))
            .expect("reader should emit ServerExited");
        match event {
            LspEvent::ServerExited {
                reason: ServerExitReason::ReadError(message),
                ..
            } => assert!(!message.is_empty()),
            other => panic!("expected ReadError ServerExited, got {other:?}"),
        }
        drop(client);
    }

    #[cfg(unix)]
    #[test]
    fn reader_emits_eof_when_child_closes_stdout() {
        let (tx, rx) = crossbeam_channel::unbounded();
        let registry = LspChildRegistry::new();
        let tmp = tempfile::tempdir().unwrap();
        let client = spawn_long_lived_client("exit 0", tx, registry, tmp.path().to_path_buf());
        let event = rx
            .recv_timeout(Duration::from_secs(30))
            .expect("reader should emit ServerExited on EOF");
        match event {
            LspEvent::ServerExited {
                reason: ServerExitReason::Eof,
                ..
            } => {}
            other => panic!("expected Eof ServerExited, got {other:?}"),
        }
        drop(client);
    }

    #[cfg(unix)]
    #[test]
    fn dropping_reaped_leader_still_cleans_live_descendant() {
        let tmp = tempfile::tempdir().unwrap();
        let (tx, _rx) = crossbeam_channel::unbounded();
        let script = format!(
            "sh -c \"trap '' TERM; echo \\$$ > desc.pid; touch ready; exec sleep 60\" & {}; exit 0",
            crate::test_gate::gate("ready", "sleep 0.02")
        );
        let mut client = spawn_long_lived_client(
            &script,
            tx,
            LspChildRegistry::new(),
            tmp.path().to_path_buf(),
        );
        assert!(
            client.wait_for_exit(Duration::from_secs(5)).is_some(),
            "leader must be reaped"
        );
        let pid: u32 = std::fs::read_to_string(tmp.path().join("desc.pid"))
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        drop(client);
        let deadline = Instant::now() + Duration::from_secs(15);
        while crate::process_identity::is_process_alive(pid) && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(20));
        }
        assert!(
            !crate::process_identity::is_process_alive(pid),
            "descendant survived drop"
        );
    }

    #[cfg(unix)]
    #[test]
    fn dropping_reaped_empty_group_does_not_leave_a_child() {
        let tmp = tempfile::tempdir().unwrap();
        let (tx, _rx) = crossbeam_channel::unbounded();
        let mut client = spawn_long_lived_client(
            "exit 0",
            tx,
            LspChildRegistry::new(),
            tmp.path().to_path_buf(),
        );
        let pid = client.child_pid();
        assert!(
            client.wait_for_exit(Duration::from_secs(5)).is_some(),
            "leader must be reaped"
        );
        drop(client);
        assert!(!crate::process_identity::is_process_alive(pid));
    }

    #[cfg(unix)]
    #[test]
    fn shutdown_error_kills_and_untracks_live_child() {
        let (tx, _rx) = crossbeam_channel::unbounded();
        let registry = LspChildRegistry::new();
        let tmp = tempfile::tempdir().unwrap();
        let mut client = spawn_long_lived_client(
            "exec sleep 60",
            tx,
            registry.clone(),
            tmp.path().to_path_buf(),
        );
        let pid = client.child_pid();
        assert!(
            registry.pids().contains(&pid),
            "child must be tracked before shutdown"
        );
        assert!(
            crate::process_identity::is_process_alive(pid),
            "child must still be running"
        );
        client.poison_writer_for_test();
        let result = client.shutdown();
        assert!(result.is_err(), "shutdown must return Err, got {result:?}");
        assert!(
            !crate::process_identity::is_process_alive(pid),
            "shutdown Err must not leave a live child"
        );
        assert!(
            !registry.pids().contains(&pid),
            "shutdown Err must untrack the child"
        );
    }
}
