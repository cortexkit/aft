//! Opt-in test diagnostics for a single checkout's completed Rust checks.

use std::collections::{HashMap, VecDeque};
use std::fmt::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, OnceLock};
use std::time::Instant;

use parking_lot::Mutex;

const MAX_EVENTS: usize = 128;

static TRACES: LazyLock<Mutex<HashMap<PathBuf, Arc<Timeline>>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

struct Timeline {
    started: Instant,
    events: Mutex<VecDeque<String>>,
    first_matched_flycheck_end: OnceLock<Instant>,
    begin_gate: Option<(
        crossbeam_channel::Sender<()>,
        crossbeam_channel::Receiver<()>,
    )>,
}

/// Records progress and persistence for a test checkout until the guard drops.
#[doc(hidden)]
pub struct CompletedRustCheckTrace {
    root: PathBuf,
    timeline: Arc<Timeline>,
}

impl CompletedRustCheckTrace {
    pub fn start(root: &Path) -> Self {
        Self::start_with_begin_gate(root, false)
    }

    /// When the manager first matched a flycheck END to its BEGIN, regardless
    /// of whether rust-analyzer then gave a usable `analyzerStatus` reply.
    pub fn first_matched_flycheck_end(&self) -> Option<Instant> {
        self.timeline.first_matched_flycheck_end.get().copied()
    }

    /// Make a fake server's first BEGIN reach the reader before the caller
    /// records the runFlycheck send. Only use with a fixture that drops its
    /// initial check and starts one in response to runFlycheck.
    pub fn wait_for_run_flycheck_begin(root: &Path) -> Self {
        Self::start_with_begin_gate(root, true)
    }

    fn start_with_begin_gate(root: &Path, gate_begin: bool) -> Self {
        let root = super::canonical(root).expect("completed-check trace checkout must exist");
        let timeline = Arc::new(Timeline {
            started: Instant::now(),
            events: Mutex::new(VecDeque::new()),
            first_matched_flycheck_end: OnceLock::new(),
            begin_gate: gate_begin.then(|| crossbeam_channel::bounded(1)),
        });
        let mut traces = TRACES.lock();
        assert!(
            !traces.contains_key(&root),
            "duplicate completed-check trace"
        );
        traces.insert(root.clone(), Arc::clone(&timeline));
        Self { root, timeline }
    }
}

impl fmt::Display for CompletedRustCheckTrace {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let events = self.timeline.events.lock();
        if events.is_empty() {
            return f.write_str("(no events recorded)");
        }
        for event in events.iter() {
            writeln!(f, "{event}")?;
        }
        Ok(())
    }
}

impl Drop for CompletedRustCheckTrace {
    fn drop(&mut self) {
        TRACES.lock().remove(&self.root);
    }
}

pub(crate) fn check_begin_read(root: &Path) {
    if let Some(timeline) = TRACES.lock().get(root) {
        if let Some((begin, _)) = &timeline.begin_gate {
            let _ = begin.try_send(());
        }
    }
}

pub(crate) fn matched_flycheck_end(root: &Path) {
    if let Some(timeline) = TRACES.lock().get(root) {
        let _ = timeline.first_matched_flycheck_end.set(Instant::now());
    }
}

pub(crate) fn wait_before_recording_run_flycheck(root: &Path, order: u64) {
    let timeline = TRACES.lock().get(root).cloned();
    if let Some((_, begin)) = timeline
        .as_ref()
        .and_then(|trace| trace.begin_gate.as_ref())
    {
        begin
            .recv_timeout(std::time::Duration::from_secs(30))
            .expect("fake server did not send BEGIN after runFlycheck");
        record(
            root,
            format_args!("runFlycheck dispatch order={order}, BEGIN already read"),
        );
    }
}

pub(crate) fn notification_received(
    root: &Path,
    pid: u32,
    order: u64,
    method: &str,
    params: Option<&serde_json::Value>,
) {
    let Some(params) = params else { return };
    if method == "textDocument/publishDiagnostics" {
        let diagnostics = params
            .get("diagnostics")
            .and_then(serde_json::Value::as_array);
        let rustc = diagnostics
            .into_iter()
            .flatten()
            .filter(|row| row["source"] == "rustc")
            .count();
        record(root, format_args!(
            "reader pid={pid} order={order} publishDiagnostics uri={:?} version={:?} diagnostics={} rustc={rustc}",
            params.get("uri"), params.get("version"), diagnostics.map_or(0, Vec::len),
        ));
        return;
    }
    if method != "$/progress" {
        return;
    }
    let Some(kind @ ("begin" | "end")) = params.pointer("/value/kind").and_then(|v| v.as_str())
    else {
        return;
    };
    record(
        root,
        format_args!(
            "reader pid={pid} order={order} progress {kind} token={:?} title={:?}",
            params.get("token"),
            params.pointer("/value/title"),
        ),
    );
}

pub(crate) fn record(root: &Path, event: fmt::Arguments<'_>) {
    let Some(timeline) = TRACES.lock().get(root).cloned() else {
        return;
    };
    let mut events = timeline.events.lock();
    let mut line = format!("+{:.3}s ", timeline.started.elapsed().as_secs_f64());
    write!(line, "{event}").expect("writing to a String cannot fail");
    if events.len() == MAX_EVENTS {
        events.pop_front();
    }
    events.push_back(line);
}
