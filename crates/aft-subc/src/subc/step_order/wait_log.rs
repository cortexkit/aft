//! Bounded observations of positions that prevent a same-step call from starting.

use super::{FileAccess, ReaderPosition, Registry, Request, StepKey};
use serde_json::Value;
use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, SystemTime};
use tokio::time::Instant;

// Position lists are sorted by the wire decoder. Keep the first few positions
// and report how many were omitted, rather than dumping a model message.
const POSITION_LIMIT: usize = 12;
const LONG_WAIT: Duration = Duration::from_millis(500);

#[derive(Clone, Copy, PartialEq, Eq)]
pub(in crate::subc) enum BashPhase {
    Queued,
    Starting,
    PermissionAsk,
    PermissionCard,
    Running,
    RemoteRegistered,
}

const BASH_PHASES: [BashPhase; 6] = [
    BashPhase::Queued,
    BashPhase::Starting,
    BashPhase::PermissionAsk,
    BashPhase::PermissionCard,
    BashPhase::Running,
    BashPhase::RemoteRegistered,
];

impl BashPhase {
    fn label(self) -> &'static str {
        match self {
            Self::Queued => "queued",
            Self::Starting => "starting",
            Self::PermissionAsk => "permission_ask",
            Self::PermissionCard => "permission_card",
            Self::Running => "running",
            Self::RemoteRegistered => "remote_registered",
        }
    }
}

#[derive(Clone)]
struct Bash {
    mode: &'static str,
    remote: bool,
    return_paths: bool,
    state: Arc<BashObservation>,
}

struct BashObservation {
    phase: AtomicU8,
    task_id: OnceLock<Box<str>>,
}

#[derive(Clone, Default)]
pub(super) struct Tool {
    name: Option<&'static str>,
    bash: Option<Bash>,
}

impl Tool {
    pub(super) fn from_body(body: &Value) -> Self {
        if !cfg!(test) && !log::log_enabled!(log::Level::Info) {
            return Self::default();
        }
        let name = body["name"]
            .as_str()
            .and_then(crate::tool_gate::canonical_tool_name);
        let bash = matches!(name, Some("bash" | "powershell")).then(|| {
            let args = &body["arguments"];
            let enabled = |key| crate::subc_translate::model_boolean(&args[key]) == Some(true);
            Bash {
                mode: if enabled("pty") {
                    "pty"
                } else if enabled("background") {
                    "background"
                } else {
                    "foreground"
                },
                remote: !args["runon"].is_null(),
                return_paths: args["return_paths"]
                    .as_array()
                    .is_some_and(|paths| !paths.is_empty()),
                state: Arc::new(BashObservation {
                    phase: AtomicU8::new(BashPhase::Starting as u8),
                    task_id: OnceLock::new(),
                }),
            }
        });
        Self { name, bash }
    }

    pub(super) fn phase(&self, phase: BashPhase) {
        if let Some(bash) = &self.bash {
            let phase = if phase == BashPhase::Running && bash.remote {
                BashPhase::RemoteRegistered
            } else {
                phase
            };
            bash.state.phase.store(phase as u8, Ordering::Relaxed);
        }
    }

    fn set_task_id(&self, task_id: &str) {
        if let Some(bash) = &self.bash {
            bash.state.task_id.get_or_init(|| task_id.into());
        }
    }

    fn bash_phase(&self) -> Option<BashPhase> {
        let phase = self.bash.as_ref()?.state.phase.load(Ordering::Relaxed);
        Some(BASH_PHASES[usize::from(phase)])
    }
}

#[derive(Clone, Copy)]
pub(super) enum Reason {
    Ready,
    Deadline,
    MissingEarlier,
    Cancelled,
    Withdrawn,
    RouteClosed,
    ScopeEnded,
    SessionStopped,
    Draining,
    ConnectionClosed,
    Terminal,
    Refusal,
    ShellStart,
    Handoff,
    HandoffReply,
    ClassifiedRead,
    Forgotten,
}

impl Reason {
    fn label(self) -> &'static str {
        match self {
            Self::Ready => "ready",
            Self::Deadline => "deadline",
            Self::MissingEarlier => "missing_earlier",
            Self::Cancelled => "cancelled",
            Self::Withdrawn => "withdrawn",
            Self::RouteClosed => "route_closed",
            Self::ScopeEnded => "scope_ended",
            Self::SessionStopped => "session_stopped",
            Self::Draining => "draining",
            Self::ConnectionClosed => "connection_closed",
            Self::Terminal => "terminal",
            Self::Refusal => "refusal",
            Self::ShellStart => "shell_start",
            Self::Handoff => "handoff",
            Self::HandoffReply => "handoff_reply",
            Self::ClassifiedRead => "classified_read",
            Self::Forgotten => "forgotten",
        }
    }
}

struct ToolAtPosition<'a> {
    request: Request,
    tool: &'a Tool,
    writes: Option<bool>,
    gate: Option<&'static str>,
}

struct ObservedTool {
    request: Request,
    tool: Tool,
    writes: Option<bool>,
    gate: Option<&'static str>,
    first_phase: Option<BashPhase>,
    arrived: Option<Instant>,
}

pub(super) struct Blocker {
    pub(super) index: u32,
    tools: Vec<ObservedTool>,
    tools_cut: usize,
    cleared: Option<(Instant, Reason)>,
    forgotten: Option<Instant>,
}

impl Blocker {
    pub(super) fn new(index: u32) -> Self {
        Self {
            index,
            tools: Vec::new(),
            tools_cut: 0,
            cleared: None,
            forgotten: None,
        }
    }

    fn add_tool(
        &mut self,
        entry: &ToolAtPosition<'_>,
        arrived: Option<Instant>,
        new_request: bool,
    ) {
        if let Some(recorded) = self
            .tools
            .iter_mut()
            .find(|old| old.request == entry.request)
        {
            // Preserve the entry snapshot. For a late keyed arrival, record
            // the effect once it takes a position and the effect is known.
            if recorded.arrived.is_some() {
                recorded.writes = entry.writes.or(recorded.writes);
            }
            return;
        }
        if self.tools.len() == 2 {
            self.tools_cut += usize::from(new_request);
            return;
        }
        self.tools.push(ObservedTool {
            request: entry.request,
            tool: entry.tool.clone(),
            writes: entry.writes,
            gate: entry.gate,
            first_phase: entry.tool.bash_phase(),
            arrived,
        });
    }

    pub(super) fn changed(&mut self, now: Instant, why: Reason, ready: bool) {
        if matches!(why, Reason::Forgotten) {
            self.forgotten = Some(now);
        }
        if ready {
            self.cleared.get_or_insert((now, why));
        } else {
            self.cleared = None;
        }
    }
}

struct Positions {
    indices: Vec<u32>,
    cut: usize,
}

impl Positions {
    fn new(indices: &[u32]) -> Self {
        let kept = indices.len().min(POSITION_LIMIT);
        Self {
            indices: indices[..kept].to_vec(),
            cut: indices.len() - kept,
        }
    }
}

pub(super) struct WaitLog {
    start: Instant,
    start_unix_ms: u128,
    earlier: Positions,
    done: Positions,
    pub(super) blockers: Vec<Blocker>,
    omitted_blockers: Vec<u64>,
}

impl WaitLog {
    pub(super) fn retained_bytes(&self) -> usize {
        // The waiter holds the log inline; count only the log's owned buffers.
        (self.earlier.indices.capacity() + self.done.indices.capacity()) * size_of::<u32>()
            + self.blockers.capacity() * size_of::<Blocker>()
            + self.omitted_blockers.capacity() * size_of::<u64>()
            + self
                .blockers
                .iter()
                .map(|blocker| blocker.tools.capacity() * size_of::<ObservedTool>())
                .sum::<usize>()
    }

    pub(super) fn begin(start: Instant, earlier: &[u32], done: &[u32]) -> Option<Self> {
        (cfg!(test) || log::log_enabled!(log::Level::Info)).then(|| Self {
            start,
            start_unix_ms: SystemTime::now()
                .duration_since(SystemTime::UNIX_EPOCH)
                .unwrap_or_default()
                .as_millis(),
            earlier: Positions::new(earlier),
            done: Positions::new(done),
            blockers: Vec::new(),
            omitted_blockers: Vec::new(),
        })
    }

    pub(super) fn add_blocker(&mut self, earlier: &[u32], offset: usize) -> Option<&mut Blocker> {
        if self.blockers.len() == POSITION_LIMIT {
            // Count each omitted dependency once, even if it is reopened again.
            // Use one bit per dependency only after the detailed records fill up.
            const BITS: usize = u64::BITS as usize;
            if self.omitted_blockers.is_empty() {
                self.omitted_blockers
                    .resize(earlier.len().div_ceil(BITS), 0);
            }
            self.omitted_blockers[offset / BITS] |= 1 << (offset % BITS);
            None
        } else {
            self.blockers.push(Blocker::new(earlier[offset]));
            self.blockers.last_mut()
        }
    }

    pub(super) fn observe_tools(
        &mut self,
        registry: &Registry,
        step: &StepKey,
        access: FileAccess,
    ) {
        for (request, earlier) in &registry.calls {
            let blocks = match access {
                FileAccess::Read => earlier.writes && !earlier.handoff.answered,
                FileAccess::Write => true,
                FileAccess::Other => earlier.writes,
            };
            if &earlier.step == step && blocks {
                if let Some(blocker) = self.blocker_mut(earlier.index) {
                    blocker.add_tool(
                        &ToolAtPosition {
                            request: *request,
                            tool: &earlier.tool,
                            writes: Some(earlier.writes),
                            gate: registry.waiters.contains_key(request).then_some("queued"),
                        },
                        None,
                        true,
                    );
                }
            }
        }
        for (request, earlier) in &registry.unrecorded {
            if &earlier.step == step
                && (access != FileAccess::Read || (earlier.writes && !earlier.handoff.answered))
            {
                if let Some(blocker) = self.blocker_mut(earlier.index) {
                    blocker.add_tool(
                        &ToolAtPosition {
                            request: *request,
                            tool: &earlier.tool,
                            writes: None,
                            gate: registry.checks.contains_key(request).then_some("key_check"),
                        },
                        None,
                        true,
                    );
                }
            }
        }
        if step.is_program() {
            for (request, writer) in &registry.writers {
                if let Some(blocker) = self.blocker_mut(writer.order) {
                    blocker.add_tool(
                        &ToolAtPosition {
                            request: *request,
                            tool: &writer.tool,
                            writes: Some(true),
                            gate: registry.waiters.contains_key(request).then_some("queued"),
                        },
                        None,
                        true,
                    );
                }
            }
        }
    }

    fn blocker_mut(&mut self, index: u32) -> Option<&mut Blocker> {
        self.blockers
            .iter_mut()
            .find(|blocker| blocker.index == index)
    }

    fn blocker_for_change(
        &mut self,
        earlier: &[u32],
        offset: usize,
        ready: bool,
    ) -> Option<&mut Blocker> {
        match self
            .blockers
            .iter()
            .position(|blocker| blocker.index == earlier[offset])
        {
            Some(blocker) => self.blockers.get_mut(blocker),
            None if !ready => self.add_blocker(earlier, offset),
            None => None,
        }
    }

    pub(super) fn release(
        self,
        (route, corr): Request,
        step: &StepKey,
        index: u32,
        tool: &Tool,
        now: Instant,
        why: Reason,
    ) {
        let elapsed = now.saturating_duration_since(self.start);
        if elapsed <= LONG_WAIT {
            return;
        }
        let mut hash = DefaultHasher::new();
        step.hash(&mut hash);
        let blockers = self
            .blockers
            .iter()
            .map(|blocker| {
                let observed = blocker
                    .tools
                    .iter()
                    .map(|entry| {
                        use std::fmt::Write as _;
                        let effect = match entry.writes {
                            Some(true) => "writes",
                            Some(false) => "reads",
                            None => "unknown",
                        };
                        let mut summary =
                            format!("{}:{effect}", entry.tool.name.unwrap_or("unknown"));
                        if let Some(bash) = &entry.tool.bash {
                            let _ = write!(
                                summary,
                                ":{}:{}:return_paths={}:phase={}->{}",
                                bash.mode,
                                if bash.remote { "remote" } else { "local" },
                                bash.return_paths,
                                entry.first_phase.map_or("unknown", BashPhase::label),
                                entry.tool.bash_phase().map_or("unknown", BashPhase::label)
                            );
                            if let Some(task_id) = bash.state.task_id.get() {
                                let _ = write!(summary, ":task={task_id}");
                            }
                        }
                        if let Some(gate) = entry.gate {
                            summary.push_str(":gate=");
                            summary.push_str(gate);
                        }
                        if let Some(at) = entry.arrived {
                            let _ = write!(
                                summary,
                                ":arrived_at={}ms",
                                at.saturating_duration_since(self.start).as_millis()
                            );
                        }
                        summary
                    })
                    .collect::<Vec<_>>()
                    .join("|");
                let resolution = blocker.cleared.map_or_else(
                    || format!("{}@{}ms", why.label(), elapsed.as_millis()),
                    |(at, reason)| {
                        format!(
                            "{}@{}ms",
                            reason.label(),
                            at.saturating_duration_since(self.start).as_millis()
                        )
                    },
                );
                let forgotten = blocker.forgotten.map_or_else(String::new, |at| {
                    format!(
                        ":forgotten_at={}ms",
                        at.saturating_duration_since(self.start).as_millis()
                    )
                });
                format!(
                    "{}:{}:tools_cut={}:release={resolution}{forgotten}",
                    blocker.index,
                    if observed.is_empty() {
                        "missing:unknown"
                    } else {
                        &observed
                    },
                    blocker.tools_cut
                )
            })
            .collect::<Vec<_>>()
            .join(",");
        let blockers_cut = self
            .omitted_blockers
            .iter()
            .map(|bits| bits.count_ones() as usize)
            .sum::<usize>();
        let line = format!(
            "step_order wait tool={} channel={} epoch={} corr={} step={:016x} index={} \
             earlier={:?} earlier_cut={} done={:?} done_cut={} start_unix_ms={} release_unix_ms={} \
             waited_ms={} release={} blockers=[{}] blockers_cut={}",
            tool.name.unwrap_or("unknown"),
            route.channel,
            route.epoch,
            corr,
            hash.finish(),
            index,
            self.earlier.indices,
            self.earlier.cut,
            self.done.indices,
            self.done.cut,
            self.start_unix_ms,
            self.start_unix_ms + elapsed.as_millis(),
            elapsed.as_millis(),
            why.label(),
            blockers,
            blockers_cut,
        );
        #[cfg(test)]
        CAPTURE.with(|lines| lines.borrow_mut().push(line.clone()));
        log::info!("{line}");
    }
}

impl Registry {
    pub(super) fn shell_phase(&self, request: Request, phase: BashPhase, task_id: Option<&str>) {
        let tool = self
            .calls
            .get(&request)
            .map(|call| &call.tool)
            .or_else(|| self.unrecorded.get(&request).map(|entry| &entry.tool));
        let writer = self.writers.get(&request).map(|writer| &writer.tool);
        for tool in tool.into_iter().chain(writer) {
            if let Some(task_id) = task_id {
                tool.set_task_id(task_id);
            }
            tool.phase(phase);
        }
    }

    pub(super) fn observe_position(
        &mut self,
        step: &StepKey,
        index: u32,
        now: Instant,
        why: Reason,
    ) {
        self.observe_change(step, index, now, why, None);
    }

    pub(super) fn observe_arrival(
        &mut self,
        step: &StepKey,
        index: u32,
        now: Instant,
        request: Request,
        new_request: bool,
    ) {
        self.observe_change(
            step,
            index,
            now,
            Reason::ClassifiedRead,
            Some((request, new_request)),
        );
    }

    fn observe_change(
        &mut self,
        step: &StepKey,
        index: u32,
        now: Instant,
        why: Reason,
        arrival: Option<(Request, bool)>,
    ) {
        let matches = |request: &Request| &self.calls[request].step == step;
        if !self.waiters.iter().any(|(request, waiter)| {
            matches(request) && waiter.log.is_some() && waiter.earlier.binary_search(&index).is_ok()
        }) {
            return;
        }
        let read_ready = self.position_ready(step, index, false);
        let write_ready = self.position_ready(step, index, true);
        let reader_ready = self.reader_position(step, index) == ReaderPosition::Ready;
        let arriving_tool = arrival.and_then(|(request, new_request)| {
            let entry = if let Some(call) = self.calls.get(&request) {
                ToolAtPosition {
                    request,
                    tool: &call.tool,
                    writes: Some(call.writes),
                    gate: self.waiters.contains_key(&request).then_some("queued"),
                }
            } else {
                ToolAtPosition {
                    request,
                    tool: &self.unrecorded.get(&request)?.tool,
                    writes: None,
                    gate: self.checks.contains_key(&request).then_some("key_check"),
                }
            };
            Some((entry, new_request))
        });
        for (request, waiter) in &mut self.waiters {
            if !matches(request) {
                continue;
            }
            let Some(log) = waiter.log.as_mut() else {
                continue;
            };
            let Ok(offset) = waiter.earlier.binary_search(&index) else {
                continue;
            };
            let ready = if waiter.reads_only {
                reader_ready
            } else if self.calls[request].writes {
                write_ready
            } else {
                read_ready
            };
            if let Some(blocker) = log.blocker_for_change(&waiter.earlier, offset, ready) {
                if let Some((entry, new_request)) = &arriving_tool {
                    if blocker.cleared.is_none() || !ready {
                        blocker.add_tool(entry, Some(now), *new_request);
                    }
                }
                blocker.changed(now, why, ready);
            }
        }
    }
}

#[cfg(test)]
thread_local! {
    static CAPTURE: std::cell::RefCell<Vec<String>> = const { std::cell::RefCell::new(Vec::new()) };
}

#[cfg(test)]
pub(super) fn take_logs() -> Vec<String> {
    CAPTURE.with(std::cell::RefCell::take)
}
