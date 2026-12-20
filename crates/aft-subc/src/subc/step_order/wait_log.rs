//! Bounded observations of positions that prevent a same-step call from starting.

use super::{Registry, Request, StepKey};
use serde_json::Value;
use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::Arc;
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
    phase: Arc<AtomicU8>,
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
        let bash = (name == Some("bash")).then(|| {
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
                phase: Arc::new(AtomicU8::new(BashPhase::Starting as u8)),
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
            bash.phase.store(phase as u8, Ordering::Relaxed);
        }
    }

    fn bash_phase(&self) -> Option<BashPhase> {
        let phase = self.bash.as_ref()?.phase.load(Ordering::Relaxed);
        Some(BASH_PHASES[usize::from(phase)])
    }
}

#[derive(Clone, Copy)]
pub(super) enum Reason {
    Ready,
    Deadline,
    Cancelled,
    Withdrawn,
    RouteClosed,
    ScopeEnded,
    Draining,
    ConnectionClosed,
    Terminal,
    Refusal,
    ShellStart,
    Handoff,
    ClassifiedRead,
    Forgotten,
}

impl Reason {
    fn label(self) -> &'static str {
        match self {
            Self::Ready => "ready",
            Self::Deadline => "deadline",
            Self::Cancelled => "cancelled",
            Self::Withdrawn => "withdrawn",
            Self::RouteClosed => "route_closed",
            Self::ScopeEnded => "scope_ended",
            Self::Draining => "draining",
            Self::ConnectionClosed => "connection_closed",
            Self::Terminal => "terminal",
            Self::Refusal => "refusal",
            Self::ShellStart => "shell_start",
            Self::Handoff => "handoff",
            Self::ClassifiedRead => "classified_read",
            Self::Forgotten => "forgotten",
        }
    }
}

struct ObservedTool {
    tool: Tool,
    effect: &'static str,
    gate: Option<&'static str>,
    entry_phase: Option<BashPhase>,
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

    fn add_tool(&mut self, tool: &Tool, writes: Option<bool>, gate: Option<&'static str>) {
        if self.tools.len() == 2 {
            self.tools_cut += 1;
            return;
        }
        self.tools.push(ObservedTool {
            tool: tool.clone(),
            effect: match writes {
                Some(true) => "writes",
                Some(false) => "reads",
                None => "unknown",
            },
            gate,
            entry_phase: tool.bash_phase(),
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
    blockers_cut: usize,
}

impl WaitLog {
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
            blockers_cut: 0,
        })
    }

    pub(super) fn add_blocker(&mut self, index: u32) {
        if self.blockers.len() == POSITION_LIMIT {
            self.blockers_cut += 1;
        } else {
            self.blockers.push(Blocker::new(index));
        }
    }

    pub(super) fn observe_tools(&mut self, registry: &Registry, step: &StepKey, writes: bool) {
        for (request, earlier) in &registry.calls {
            if &earlier.step == step && (writes || earlier.writes) {
                if let Some(blocker) = self.blocker_mut(earlier.index) {
                    let gate = registry.waiters.contains_key(request).then_some("queued");
                    blocker.add_tool(&earlier.tool, Some(earlier.writes), gate);
                }
            }
        }
        for (request, earlier) in &registry.unrecorded {
            if &earlier.step == step {
                if let Some(blocker) = self.blocker_mut(earlier.index) {
                    let gate = registry.checks.contains_key(request).then_some("key_check");
                    blocker.add_tool(&earlier.tool, None, gate);
                }
            }
        }
    }

    fn blocker_mut(&mut self, index: u32) -> Option<&mut Blocker> {
        self.blockers
            .iter_mut()
            .find(|blocker| blocker.index == index)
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
                        let mut summary =
                            format!("{}:{}", entry.tool.name.unwrap_or("unknown"), entry.effect);
                        if let Some(bash) = &entry.tool.bash {
                            use std::fmt::Write as _;
                            let _ = write!(
                                summary,
                                ":{}:{}:return_paths={}:phase={}->{}",
                                bash.mode,
                                if bash.remote { "remote" } else { "local" },
                                bash.return_paths,
                                entry.entry_phase.map_or("unknown", BashPhase::label),
                                entry.tool.bash_phase().map_or("unknown", BashPhase::label)
                            );
                        }
                        if let Some(gate) = entry.gate {
                            summary.push_str(":gate=");
                            summary.push_str(gate);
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
            self.blockers_cut,
        );
        #[cfg(test)]
        CAPTURE.with(|lines| lines.borrow_mut().push(line.clone()));
        log::info!("{line}");
    }
}

impl Registry {
    pub(super) fn shell_phase(&self, request: Request, phase: BashPhase) {
        if let Some(call) = self.calls.get(&request) {
            call.tool.phase(phase);
        } else if let Some(entry) = self.unrecorded.get(&request) {
            entry.tool.phase(phase);
        }
    }

    pub(super) fn observe_position(
        &mut self,
        step: &StepKey,
        index: u32,
        now: Instant,
        why: Reason,
    ) {
        let matches = |request: &Request| &self.calls[request].step == step;
        if !self.waiters.iter().any(|(request, waiter)| {
            matches(request)
                && waiter
                    .log
                    .as_ref()
                    .is_some_and(|log| log.blockers.iter().any(|blocker| blocker.index == index))
        }) {
            return;
        }
        let read_ready = self.position_ready(step, index, false);
        let write_ready = self.position_ready(step, index, true);
        for (request, waiter) in &mut self.waiters {
            if matches(request) {
                if let Some(blocker) = waiter.log.as_mut().and_then(|log| log.blocker_mut(index)) {
                    let ready = if self.calls[request].writes {
                        write_ready
                    } else {
                        read_ready
                    };
                    blocker.changed(now, why, ready);
                }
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
