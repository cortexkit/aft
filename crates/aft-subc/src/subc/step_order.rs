//! Admission ordering for model calls on the tool-provider route.

use super::tool_provider::RouteRole;
use super::{
    queued_call, route_key, DecodedFrame, RequestFrameMeta, RouteChannel, RouteIdentity, SubcError,
};
use crate::db::call_ledger::{Admission as LedgerAdmission, Key as LedgerKey, ScopeIdentity};
use crate::protocol::Response;
use cortexkit_role_tool_provider::call::{self, CallStep};
use cortexkit_role_tool_provider::stop_session::SessionKey as StopKey;
use serde_json::Value;
use std::collections::{BTreeSet, HashMap, HashSet, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use subc_protocol::{ErrorBody, Frame, FrameType};
use tokio::sync::Notify;
use tokio::time::Instant;

mod build_job;
#[cfg(test)]
mod build_job_tests;
mod census;
mod closed_shell;
mod program_job;
#[cfg(test)]
mod program_job_tests;
mod reader;
#[cfg(test)]
mod reader_tests;
#[cfg(test)]
mod tests;
mod wait_log;
use build_job::{Limits, Overtaken, Runon};
pub(super) use census::retained_memory;
use program_job::Writer;
use reader::{PersonalReader, ReaderPosition, WaitingPersonalReader};
pub(super) use wait_log::BashPhase;
use wait_log::{Reason, Tool, WaitLog};

// Build-server jobs wait longer for earlier writers; see `build_job`.
const MAX_WAIT: Duration = Duration::from_secs(2);
const RECENT_IDLE: Duration = Duration::from_secs(60);
// Overflow falls back to no-step behavior, without refusing a tool call.
const ACTIVE_STEPS_PER_SESSION: usize = 64;
const ACTIVE_STEPS: usize = 512;
const ACTIVE_CALLS_PER_SESSION: usize = 256;
const ACTIVE_CALLS: usize = 2048;
const WAITERS_PER_SESSION: usize = 16;
// Let a session hold a batch of file reads without increasing the byte budget.
const READER_WAITERS_PER_SESSION: usize = 32;
const WAITERS: usize = 128;
const WAITER_BYTES_PER_SESSION: usize = 8 * 1024 * 1024;
const WAITER_BYTES: usize = 32 * 1024 * 1024;
const RECENT_STEPS_PER_SESSION: usize = 32;
const RECENT_STEPS: usize = 512;
const RECENT_POSITIONS: usize = 1024;
// Calls that carry a step but reached dispatch without taking a position.
const UNRECORDED: usize = ACTIVE_CALLS;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum FileAccess {
    Read,
    Write,
    Other,
}

fn file_access(name: &str, args: &Value) -> Option<FileAccess> {
    use FileAccess::{Other, Read, Write};
    Some(match crate::tool_gate::canonical_tool_name(name)? {
        "edit" | "write" | "apply_patch" | "aft_delete" | "aft_move" | "powershell" => Write,
        "bash" if Runon::of(args).changes_local_files() => Write,
        "ast_grep_replace" if args.get("dryRun").and_then(Value::as_bool) == Some(true) => Read,
        "ast_grep_replace" => Write,
        "aft_safety"
            if matches!(
                args.get("op").and_then(Value::as_str),
                Some("undo" | "restore")
            ) =>
        {
            Write
        }
        "read" | "grep" | "glob" | "aft_search" | "aft_outline" | "aft_zoom" | "aft_callgraph"
        | "aft_inspect" | "aft_conflicts" | "ast_grep_search" => Read,
        "bash" | "bash_status" | "bash_watch" | "bash_kill" | "bash_write" | "aft_safety" => Other,
        _ => return None,
    })
}

fn frame_access(frame: &DecodedFrame) -> FileAccess {
    let Ok(body) = frame.body() else {
        return FileAccess::Other;
    };
    file_access(
        body["name"].as_str().unwrap_or_default(),
        body.get("arguments").unwrap_or(&Value::Null),
    )
    .unwrap_or(FileAccess::Other)
}

pub(super) fn shell_starts_in_background(args: &Value) -> bool {
    ["background", "pty"].iter().any(|key| {
        args.get(*key)
            .and_then(crate::subc_translate::model_boolean)
            == Some(true)
    })
}

type Request = (RouteChannel, u64);

fn request(frame: &Frame) -> Request {
    (
        route_key(frame.header.channel, frame.header.epoch),
        frame.header.corr,
    )
}

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
struct SessionKey {
    principal: String,
    harness: String,
    session: String,
}

impl SessionKey {
    fn of(owner: &RouteIdentity) -> Self {
        Self {
            principal: super::tool_provider::ledger_carrier(&owner.spawn_principal),
            harness: owner.harness.clone(),
            session: owner.session.clone(),
        }
    }
}

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
struct StepKey(SessionKey, String);

#[derive(Default)]
struct Position {
    calls: usize,
    writers: usize,
    // A reply releases readers even if the writer still holds its position for other calls.
    answered_writers: usize,
}

struct Step {
    active: HashMap<u32, Position>,
    /// Positions where a request settled after the last request there arrived.
    /// This alone does not make a position finished; see `Registry`.
    settled: BTreeSet<u32>,
    touched: Instant,
}

struct Recent {
    /// As `Step::settled`, kept after the step's last tracked call ended.
    settled: BTreeSet<u32>,
    touched: Instant,
}

struct Call {
    step: StepKey,
    index: u32,
    tool: Tool,
    writes: bool,
    background_shell: bool,
    /// A `bash` call that copies its folder to a build server.
    job: bool,
    /// The task of a shell command that started on this machine.
    local_task: Option<Box<str>>,
    shell: Option<Box<closed_shell::Shell>>,
    handoff: Handoff,
    gate_checked: bool,
    personal_writer: bool,
    personal_reader: Option<PersonalReader>,
}

/// Whether a dispatched call's reply was taken over by another path (a
/// cancellation, a yield, a shell moved to the background) and whether its
/// work has stopped. A call handed off this way may still be changing files
/// after its reply is sent, so its position settles only once both are true.
#[derive(Default)]
struct Handoff {
    handed_off: bool,
    stopped: bool,
    answered: bool,
}

/// The position of a call that carries a step but went on without taking a
/// position in the registry: a keyed call before its ledger check, a call
/// refused before that check, a malformed step, or a call past the tracking
/// limits. Its terminal reply still tells later calls of the step that this
/// position is settled, so they do not wait out the bound for it. When its
/// reply is handed off, the position settles when its work stops instead, as
/// for a call that took a position.
struct Unrecorded {
    step: StepKey,
    index: u32,
    touched: Instant,
    handoff: Handoff,
    tool: Tool,
    writes: bool,
}

struct Waiter {
    frame: DecodedFrame,
    earlier: Vec<u32>,
    limits: Limits,
    since: Instant,
    keepalive_at: Instant,
    /// See `Call::job`.
    job: bool,
    reads_only: bool,
    owner: RouteIdentity,
    ledger: Option<LedgerCall>,
    log: Option<WaitLog>,
}

#[derive(Clone, PartialEq)]
pub(super) struct LedgerCall {
    pub key: LedgerKey,
    pub digest: String,
    pub scope: Option<ScopeIdentity>,
}

/// A call a session stop took out of the gate before it could start.
pub(super) struct StoppedCall {
    pub frame: DecodedFrame,
    pub owner: RouteIdentity,
    pub ledger: Option<LedgerCall>,
    /// The lookup of the call's key, when the gate had not read its result
    /// yet. An earlier call may have run under the key.
    pub check: Option<Arc<KeyCheckResult>>,
}

struct KeyCheck {
    frame: DecodedFrame,
    owner: RouteIdentity,
    ledger: LedgerCall,
    until: Instant,
    /// See `Call::job`.
    job: bool,
    outcome: Arc<KeyCheckResult>,
}

#[derive(Default)]
pub(super) struct KeyCheckResult(Arc<KeyCheckSlot>);

/// Shared with the lookup's own job, which stores the result here, so the
/// ledger job that runs next can read it. `abandoned` counts references to
/// `KeyCheckResult`, so the lookup job holds only this slot.
type KeyCheckSlot = Mutex<Option<CheckedKey>>;

impl KeyCheckResult {
    pub(super) fn slot(&self) -> Arc<KeyCheckSlot> {
        self.0.clone()
    }

    pub(super) fn take(&self) -> Option<CheckedKey> {
        self.0.lock().unwrap().take()
    }

    pub(super) fn is_unread(&self) -> bool {
        self.0.lock().unwrap().is_some()
    }

    /// True once the gate has dropped its reference to this probe's outcome:
    /// it stopped waiting at the deadline (or the request left the gate), so a
    /// result stored now is never read, and neither are its timings.
    pub(super) fn abandoned(outcome: &Arc<Self>) -> bool {
        Arc::strong_count(outcome) == 1
    }
}

type CheckedKey = (
    Result<Option<LedgerAdmission>, Response>,
    super::persistence::timing::DbTiming,
);

pub(super) enum Resume {
    Allowed,
    Retry,
    Replay(Box<Result<LedgerAdmission, Response>>),
}

pub(super) struct ReadyFrame {
    pub frame: DecodedFrame,
    pub resume: Resume,
}

pub(super) struct Withdrawal {
    pub call: LedgerCall,
    pub request: DecodedFrame,
    charge: WaitCharge,
}

#[derive(Clone)]
struct WaitCharge {
    session: SessionKey,
    bytes: usize,
    /// See `Call::job`.
    job: bool,
}

pub(super) struct CustodyCompletion {
    order: Arc<StepOrder>,
    root: super::ProjectRootId,
    key: LedgerKey,
    replays: Vec<Withdrawal>,
}

impl CustodyCompletion {
    pub(super) fn replay(&mut self, claim: Withdrawal) {
        self.replays.push(claim);
    }
}

impl Drop for CustodyCompletion {
    fn drop(&mut self) {
        self.order
            .finish_custody(&self.root, &self.key, std::mem::take(&mut self.replays));
    }
}

/// Step positions and the requests at them.
///
/// A position is finished exactly when a request at it has settled since the
/// last request at it arrived, and no request at it that the registry holds is
/// unfinished. A request settles at its terminal reply, or, when that reply
/// was handed off, once its work stops (a background shell settles when it
/// starts). Held requests are both the calls that took a position (`calls`)
/// and the calls that went on without one (`unrecorded`), including
/// handed-off ones that have not stopped.
///
/// The `settled` sets record only the first half of that rule; whether a
/// position is finished is always derived from them together with the
/// requests still held (`position_finished`, `ready`). Every arriving request
/// at a position, held or not, removes the position from `settled`. So a
/// request the registry could not hold (past every limit), or later forgot
/// (expiry, a closed route), never leaves its position finished on an older
/// reply: later calls of the step wait out the bound for it instead.
#[derive(Default)]
struct Registry {
    closed_shells: HashSet<Request>,
    steps: HashMap<StepKey, Step>,
    recent: HashMap<StepKey, Recent>,
    calls: HashMap<Request, Call>,
    unrecorded: HashMap<Request, Unrecorded>,
    waiters: HashMap<Request, Waiter>,
    personal_readers: HashMap<Request, WaitingPersonalReader>,
    /// Running calls that may change files, for the jobs of Code Mode programs.
    writers: HashMap<Request, Writer>,
    checks: HashMap<Request, KeyCheck>,
    replays: VecDeque<Withdrawal>,
    withdrawing: HashMap<(super::ProjectRootId, LedgerKey), Vec<WaitCharge>>,
    /// By job request: earlier calls the job went on without.
    overtaken: HashMap<Request, (StepKey, Overtaken)>,
}

fn insert_settled(settled: &mut BTreeSet<u32>, index: u32) -> Option<u32> {
    settled.insert(index);
    // Forgetting a settlement only makes a later call wait longer.
    (settled.len() > RECENT_POSITIONS)
        .then(|| settled.pop_first())
        .flatten()
}

impl Registry {
    /// Whether a position of the step is finished, by the rule on `Registry`.
    fn position_finished(&self, key: &StepKey, index: u32) -> bool {
        let settled = match self.steps.get(key) {
            Some(step) => !step.active.contains_key(&index) && step.settled.contains(&index),
            None => self
                .recent
                .get(key)
                .is_some_and(|recent| recent.settled.contains(&index)),
        };
        settled && !self.unrecorded_at(key, index)
    }

    /// Whether a call of the step that comes after the `earlier` positions may
    /// start. Each earlier position must be finished, except that a call that
    /// does not change files may run beside earlier tracked calls that do not
    /// change files either. A call that went on untracked may change files.
    fn ready(&self, key: &StepKey, earlier: &[u32], writes: bool) -> bool {
        earlier
            .iter()
            .all(|&index| self.position_ready(key, index, writes))
    }

    fn position_ready(&self, key: &StepKey, index: u32, writes: bool) -> bool {
        match self.steps.get(key).and_then(|step| step.active.get(&index)) {
            Some(position) => !writes && position.writers == 0 && !self.unrecorded_at(key, index),
            // Until the earlier call arrives we cannot tell whether it writes.
            None => self.position_finished(key, index),
        }
    }

    /// Record that a request at this position settled. The position is
    /// finished only once no other request held there is unfinished.
    fn settle_position(&mut self, key: StepKey, index: u32, now: Instant) {
        if let Some(step) = self.steps.get_mut(&key) {
            step.touched = now;
            if let Some(forgotten) = insert_settled(&mut step.settled, index) {
                self.observe_position(&key, forgotten, now, Reason::Forgotten);
            }
            return;
        }
        let mut recent = self.recent.remove(&key).unwrap_or(Recent {
            settled: BTreeSet::new(),
            touched: now,
        });
        insert_settled(&mut recent.settled, index);
        recent.touched = now;
        self.remember(key, recent);
    }

    /// A request arrived at this position: an earlier settlement no longer
    /// counts, so only a reply that comes after it can finish the position.
    fn reopen_position(&mut self, key: &StepKey, index: u32) {
        if let Some(step) = self.steps.get_mut(key) {
            step.settled.remove(&index);
        }
        if let Some(recent) = self.recent.get_mut(key) {
            recent.settled.remove(&index);
        }
    }

    fn can_track(&self, key: &StepKey) -> bool {
        (self.steps.contains_key(key)
            || (self.steps.len() < ACTIVE_STEPS
                && self
                    .steps
                    .keys()
                    .filter(|existing| existing.0 == key.0)
                    .count()
                    < ACTIVE_STEPS_PER_SESSION))
            && self.calls.len() < ACTIVE_CALLS
            && self
                .calls
                .values()
                .filter(|call| call.step.0 == key.0)
                .count()
                < ACTIVE_CALLS_PER_SESSION
    }

    /// Whether the session may have one more call held here. Build-server jobs
    /// wait much longer than other calls, so they are counted apart: they never
    /// use up the room of the others, and each one the registry can track may
    /// wait.
    fn can_wait(&self, session: &SessionKey, size: usize, job: bool, reads_only: bool) -> bool {
        let (session_limit, limit) = if job {
            (ACTIVE_CALLS_PER_SESSION, ACTIVE_CALLS)
        } else if reads_only {
            (READER_WAITERS_PER_SESSION, WAITERS)
        } else {
            (WAITERS_PER_SESSION, WAITERS)
        };
        let waiters = self.waiters.iter().map(|(request, waiter)| {
            let own = &self.calls[request].step.0 == session;
            (waiter.job, own, waiter.frame.frame.body.len())
        });
        let checks = self.checks.values().map(|check| {
            let own = &SessionKey::of(&check.owner) == session;
            (check.job, own, check.frame.frame.body.len())
        });
        let charges = self
            .withdrawing
            .values()
            .flatten()
            .chain(self.replays.iter().map(|claim| &claim.charge))
            .map(|charge| (charge.job, &charge.session == session, charge.bytes));
        let (mut count, mut total) = (0, 0);
        let (mut local_bytes, mut total_bytes) = (size, size);
        for (_, own, bytes) in waiters
            .chain(checks)
            .chain(charges)
            .filter(|(held_job, ..)| *held_job == job)
        {
            total += 1;
            total_bytes += bytes;
            if own {
                count += 1;
                local_bytes += bytes;
            }
        }
        total < limit
            && count < session_limit
            && local_bytes <= WAITER_BYTES_PER_SESSION
            && total_bytes <= WAITER_BYTES
    }

    fn remember(&mut self, key: StepKey, recent: Recent) {
        let mut own_count = 0;
        let oldest = self
            .recent
            .iter()
            .filter(|(candidate, _)| {
                let own = candidate.0 == key.0;
                own_count += usize::from(own);
                own
            })
            .min_by_key(|(_, entry)| entry.touched)
            .map(|(key, _)| key.clone());
        if own_count >= RECENT_STEPS_PER_SESSION || self.recent.len() >= RECENT_STEPS {
            let Some(oldest) = oldest else { return };
            self.recent.remove(&oldest);
        }
        self.recent.insert(key, recent);
    }

    fn expire(&mut self, now: Instant) {
        self.settle_closed_shells(now);
        // Forgetting a request never finishes its position on a settlement
        // from before the request arrived: its arrival withdrew that one.
        self.recent
            .retain(|_, entry| now - entry.touched < RECENT_IDLE);
        self.expire_writers(now);
        let forgotten: Vec<_> = if self.waiters.is_empty() {
            Vec::new()
        } else {
            self.unrecorded
                .values()
                .filter(|entry| now - entry.touched >= RECENT_IDLE)
                .map(|entry| (entry.step.clone(), entry.index))
                .collect()
        };
        self.unrecorded
            .retain(|_, entry| now - entry.touched < RECENT_IDLE);
        for (step, index) in forgotten {
            self.observe_position(&step, index, now, Reason::Forgotten);
        }
        // Some long-lived calls hand their result back on a different route.
        // Forget stale observations, but leave a queued request to its own
        // dispatch deadline even if the frame loop was suspended.
        let count = self.steps.len();
        let closed_shell_steps: HashSet<_> = self
            .closed_shells
            .iter()
            .map(|request| &self.calls[request].step)
            .collect();
        // A permission question can stay open longer than the idle retention
        // time. Its writer is still live, even before a reader arrives.
        let personal_steps: HashSet<_> = self
            .calls
            .values()
            .filter(|call| call.personal_writer || call.personal_reader.is_some())
            .map(|call| &call.step)
            .chain(self.personal_readers.values().map(|waiter| &waiter.step))
            .collect();
        self.steps.retain(|key, step| {
            now - step.touched < RECENT_IDLE
                || closed_shell_steps.contains(key)
                || personal_steps.contains(key)
                || self
                    .waiters
                    .keys()
                    .any(|request| &self.calls[request].step == key)
        });
        if self.steps.len() != count {
            self.calls
                .retain(|_, call| self.steps.contains_key(&call.step));
        }
        shrink_sparse(&mut self.steps);
        shrink_sparse(&mut self.calls);
        shrink_sparse(&mut self.waiters);
        shrink_sparse(&mut self.personal_readers);
        shrink_sparse(&mut self.recent);
        shrink_sparse(&mut self.unrecorded);
        shrink_sparse(&mut self.checks);
        shrink_sparse(&mut self.withdrawing);
        shrink_sparse(&mut self.overtaken);
        if self.replays.capacity() > 64 && self.replays.capacity() / 4 > self.replays.len() {
            self.replays.shrink_to((self.replays.len() * 2).max(16));
        }
    }

    fn finish(&mut self, request: Request, now: Instant, why: Reason) -> bool {
        self.release_waiter(request, now, why);
        self.closed_shells.remove(&request);
        let Some(call) = self.calls.remove(&request) else {
            return false;
        };
        let step = self.steps.get_mut(&call.step).expect("registered step");
        step.touched = now;
        let position = step
            .active
            .get_mut(&call.index)
            .expect("registered position");
        position.calls -= 1;
        position.writers -= usize::from(call.writes);
        position.answered_writers -= usize::from(call.writes && call.handoff.answered);
        if position.calls == 0 {
            step.active.remove(&call.index);
        }
        // Other requests still held at the position keep it unfinished.
        let forgotten = insert_settled(&mut step.settled, call.index);
        if step.active.is_empty() {
            let step = self.steps.remove(&call.step).expect("registered step");
            // A follower already in transit may not have seen the reply yet.
            self.remember(
                call.step.clone(),
                Recent {
                    settled: step.settled,
                    touched: now,
                },
            );
        }
        if let Some(forgotten) = forgotten {
            self.observe_position(&call.step, forgotten, now, Reason::Forgotten);
        }
        self.observe_position(&call.step, call.index, now, why);
        self.finish_overtaken(&call.step, call.index);
        true
    }

    fn note_unrecorded(
        &mut self,
        request: Request,
        step: StepKey,
        index: u32,
        now: Instant,
        tool: Tool,
        writes: bool,
    ) {
        // The new request withdraws any earlier settlement of its position,
        // even when it cannot be held below.
        self.reopen_position(&step, index);
        // Past the limit a reply settles nothing, and later calls of the step
        // wait out the bound for this position as they would without a record.
        let new_request = !self.unrecorded.contains_key(&request);
        if self.unrecorded.len() < UNRECORDED || !new_request {
            self.unrecorded.insert(
                request,
                Unrecorded {
                    step: step.clone(),
                    index,
                    touched: now,
                    handoff: Handoff::default(),
                    tool,
                    writes,
                },
            );
        }
        self.observe_arrival(&step, index, now, request, new_request);
    }

    /// Record that a call that never took a position settled. Other requests
    /// still held at its position, such as the original of a refused retry,
    /// keep the position unfinished until they settle too.
    fn finish_unrecorded(&mut self, request: Request, now: Instant, why: Reason) -> bool {
        let Some(Unrecorded { step, index, .. }) = self.unrecorded.remove(&request) else {
            return false;
        };
        self.settle_position(step.clone(), index, now);
        self.observe_position(&step, index, now, why);
        self.finish_overtaken(&step, index);
        true
    }

    /// Whether a call that went on without taking a position, at this position
    /// of the step, has not settled yet. Such a call may still be changing
    /// files, so the position cannot count as finished while it runs.
    fn unrecorded_at(&self, step: &StepKey, index: u32) -> bool {
        self.unrecorded
            .values()
            .any(|entry| entry.index == index && &entry.step == step)
    }

    /// The handoff state of a call, whether or not it took a position.
    fn handoff_state(&mut self, request: Request) -> Option<&mut Handoff> {
        if let Some(call) = self.calls.get_mut(&request) {
            return Some(&mut call.handoff);
        }
        if let Some(entry) = self.unrecorded.get_mut(&request) {
            return Some(&mut entry.handoff);
        }
        self.writers
            .get_mut(&request)
            .map(|writer| &mut writer.handoff)
    }

    /// Settle the position of a call whose work is over, whether or not it
    /// took a position or carries a step at all.
    fn settle(&mut self, request: Request, now: Instant, why: Reason) -> bool {
        let writer_ended = self.end_writer(request, now, why);
        self.finish(request, now, why) || self.finish_unrecorded(request, now, why) || writer_ended
    }

    fn release_waiter(&mut self, request: Request, now: Instant, why: Reason) -> Option<Waiter> {
        let mut waiter = self.waiters.remove(&request)?;
        let call = &self.calls[&request];
        if let Some(log) = waiter.log.take() {
            log.release(request, &call.step, call.index, &call.tool, now, why);
        }
        Some(waiter)
    }

    fn take_pending(
        &mut self,
        keep_position: bool,
        why: Reason,
        mut matches: impl FnMut(&RouteIdentity, Request, Option<&LedgerCall>) -> bool,
    ) -> Vec<(DecodedFrame, Option<LedgerCall>)> {
        let waiting: Vec<_> = self
            .waiters
            .iter()
            .filter_map(|(&request, waiter)| {
                matches(&waiter.owner, request, waiter.ledger.as_ref()).then_some(request)
            })
            .collect();
        let checking: Vec<_> = self
            .checks
            .iter()
            .filter_map(|(&request, check)| {
                matches(&check.owner, request, Some(&check.ledger)).then_some(request)
            })
            .collect();
        let mut removed = Vec::with_capacity(waiting.len() + checking.len());
        for request in waiting {
            let now = Instant::now();
            let waiter = self
                .release_waiter(request, now, why)
                .expect("claimed step waiter");
            if keep_position {
                self.calls
                    .get_mut(&request)
                    .expect("claimed step position")
                    .gate_checked = false;
            } else {
                self.finish(request, now, why);
            }
            removed.push((waiter.frame, waiter.ledger));
        }
        for request in checking {
            let check = self
                .checks
                .remove(&request)
                .expect("claimed step key check");
            if keep_position {
                let ledger = check.ledger.clone();
                let frame = StepOrder::observe_check(self, check);
                removed.push((frame, Some(ledger)));
            } else {
                removed.push((check.frame, Some(check.ledger)));
            }
        }
        removed
    }
}

fn shrink_sparse<K: Eq + std::hash::Hash, V>(map: &mut HashMap<K, V>) {
    if map.capacity() > 64 && map.capacity() / 4 > map.len() {
        map.shrink_to((map.len() * 2).max(16));
    }
}

#[derive(Default)]
pub(super) struct StepOrder {
    registry: Mutex<Registry>,
    changed: Notify,
    #[cfg(test)]
    waiter_added: Notify,
}

pub(super) enum Admission {
    Ready(DecodedFrame),
    Wait,
    Invalid(DecodedFrame, ErrorBody),
}

impl StepOrder {
    pub(super) fn tracked() -> Arc<Self> {
        let order = Arc::new(Self::default());
        census::INSTANCES.register(&order);
        order
    }

    pub(super) fn admit(&self, frame: DecodedFrame, owner: Option<&RouteIdentity>) -> Admission {
        let Some(owner) = owner.filter(|owner| owner.role == RouteRole::ToolProviderV1) else {
            return Admission::Ready(frame);
        };
        let Ok(body) = frame.body() else {
            return Admission::Ready(frame);
        };
        let name = body.get("name").and_then(Value::as_str).unwrap_or_default();
        if body
            .get("op")
            .and_then(Value::as_str)
            .is_some_and(|op| op != "tool.call")
            || super::tool_provider::recognized_operation(name)
        {
            return Admission::Ready(frame);
        }
        let args = body.get("arguments").unwrap_or(&Value::Null);
        let writes = file_access(name, args) == Some(FileAccess::Write);
        if writes {
            self.registry.lock().unwrap().note_writer(&frame, owner);
        }
        let step = match call::step(body) {
            Ok(Some(step)) => step,
            Ok(None) => return Admission::Ready(frame),
            Err(error) => {
                // The refusal still settles the position the call claims, so
                // its siblings do not wait out the bound for it.
                if let Some((message_id, index)) = claimed_position(body) {
                    self.registry.lock().unwrap().note_unrecorded(
                        request(&frame.frame),
                        StepKey(SessionKey::of(owner), message_id),
                        index,
                        Instant::now(),
                        Tool::from_body(body),
                        writes,
                    );
                }
                return Admission::Invalid(frame, error);
            }
        };
        let background_shell =
            matches!(name, "bash" | "powershell") && shell_starts_in_background(args);
        // Keyed calls are ordered only after normal admission validation and
        // a durable check that there is no existing execution to replay. Until
        // then a refusal can reply without the call taking a position, and
        // that reply must still settle the position for later calls.
        if body.get("call_key").is_some() && !owner.personal_permissions() {
            self.registry.lock().unwrap().note_unrecorded(
                request(&frame.frame),
                StepKey(SessionKey::of(owner), step.message_id),
                step.index,
                Instant::now(),
                Tool::from_body(body),
                writes,
            );
            self.changed.notify_one();
            return Admission::Ready(frame);
        }
        let admission = Self::register(
            &mut self.registry.lock().unwrap(),
            frame,
            owner,
            step,
            background_shell,
            None,
            !owner.personal_permissions(),
        );
        self.changed.notify_one();
        admission
    }

    fn register(
        registry: &mut Registry,
        mut frame: DecodedFrame,
        owner: &RouteIdentity,
        step: CallStep,
        background_shell: bool,
        ledger: Option<LedgerCall>,
        gate: bool,
    ) -> Admission {
        let request = request(&frame.frame);
        let now = Instant::now();
        let limits = Limits::of(&frame, owner);
        let job = build_job::is_job(&frame);
        let access = frame_access(&frame);
        let writes = access == FileAccess::Write;
        let shell = writes
            && frame.body().is_ok_and(|body| {
                matches!(
                    body["name"]
                        .as_str()
                        .and_then(crate::tool_gate::canonical_tool_name),
                    Some("bash" | "powershell")
                )
            });
        let reads_only = access == FileAccess::Read;
        registry.expire(now);
        let existing = registry.calls.get(&request);
        if existing.is_some_and(|call| call.gate_checked || !gate) {
            return Admission::Ready(frame);
        }
        let key = StepKey(SessionKey::of(owner), step.message_id);
        let earlier: Vec<_> = step
            .earlier
            .iter()
            .copied()
            .filter(|index| step.done.binary_search(index).is_err())
            .collect();
        let release = registry.release_reason(&key, &earlier, access, limits, now);
        let ready = !gate || release.is_some();
        let existing = existing.is_some();
        let untracked = !existing && !registry.can_track(&key);
        let goes_on = ready
            || untracked
            || !registry.can_wait(&key.0, frame.frame.body.len(), job, reads_only);
        if job && gate && goes_on && !matches!(release, Some(Reason::Ready)) {
            registry.note_overtaken(request, &key, &earlier);
        }
        if untracked || (goes_on && !ready) {
            if !existing {
                let tool = frame
                    .body()
                    .ok()
                    .map_or_else(Tool::default, Tool::from_body);
                registry.note_unrecorded(request, key, step.index, now, tool, writes);
            }
            return Admission::Ready(frame);
        }
        let recent = registry.recent.remove(&key);
        let active = registry.steps.entry(key.clone()).or_insert_with(|| Step {
            settled: recent.map_or_else(BTreeSet::new, |recent| recent.settled),
            active: HashMap::new(),
            touched: now,
        });
        active.touched = now;
        let new_request = if let Some(call) = registry.calls.get_mut(&request) {
            call.gate_checked = gate;
            call.background_shell = background_shell;
            false
        } else {
            let unrecorded = registry.unrecorded.remove(&request);
            let new_request = unrecorded.is_none();
            // A new request withdraws any earlier settlement of its position.
            active.settled.remove(&step.index);
            let position = active.active.entry(step.index).or_default();
            position.calls += 1;
            position.writers += usize::from(writes);
            let tool = unrecorded.map_or_else(
                || {
                    frame
                        .body()
                        .ok()
                        .map_or_else(Tool::default, Tool::from_body)
                },
                |entry| entry.tool,
            );
            registry.calls.insert(
                request,
                Call {
                    step: key.clone(),
                    index: step.index,
                    tool,
                    writes,
                    background_shell,
                    job,
                    local_task: None,
                    shell: shell.then(Box::default),
                    handoff: Handoff::default(),
                    gate_checked: gate,
                    personal_writer: owner.personal_permissions() && writes,
                    personal_reader: (owner.personal_permissions()
                        && reads_only
                        && !earlier.is_empty())
                    .then(|| PersonalReader::new(earlier.clone(), limits, &frame)),
                },
            );
            new_request
        };
        let admission = if ready {
            if gate {
                registry.calls[&request].tool.phase(BashPhase::Starting);
            }
            Admission::Ready(frame)
        } else {
            registry.calls[&request].tool.phase(BashPhase::Queued);
            frame.phase_trace.begin_pre_dispatch_wait("step_order");
            let log = WaitLog::begin(Instant::now(), &step.earlier, &step.done).map(|mut log| {
                for (offset, &index) in earlier.iter().enumerate() {
                    let ready = if reads_only {
                        registry.reader_position(&key, index) == ReaderPosition::Ready
                    } else {
                        registry.position_ready(&key, index, writes)
                    };
                    if !ready {
                        let _ = log.add_blocker(&earlier, offset);
                    }
                }
                log.observe_tools(registry, &key, access);
                log
            });
            let keepalive_at = build_job::first_keepalive(&frame);
            registry.waiters.insert(
                request,
                Waiter {
                    frame,
                    earlier,
                    limits,
                    since: now,
                    keepalive_at,
                    job,
                    reads_only,
                    owner: owner.clone(),
                    ledger,
                    log,
                },
            );
            Admission::Wait
        };
        registry.observe_arrival(&key, step.index, now, request, new_request);
        // An earlier call that arrives late may turn out to change no files.
        registry.finish_overtaken(&key, step.index);
        admission
    }

    fn register_check(registry: &mut Registry, check: KeyCheck, gate: bool) -> Admission {
        let body = check.frame.body().expect("validated tool call");
        // Only a program's job is checked without a step of its own.
        let step = call::step(body)
            .expect("validated step")
            .unwrap_or_else(|| registry.program_step(&check.frame, &check.owner));
        let name = body["name"].as_str().unwrap_or_default();
        let args = body.get("arguments").unwrap_or(&Value::Null);
        let background =
            gate && matches!(name, "bash" | "powershell") && shell_starts_in_background(args);
        Self::register(
            registry,
            check.frame,
            &check.owner,
            step,
            background,
            Some(check.ledger),
            gate,
        )
    }

    // A replay or a request removed from the queue by withdrawal does not
    // wait for dependencies. Its reply still settles the position for followers.
    fn observe_check(registry: &mut Registry, check: KeyCheck) -> DecodedFrame {
        let Admission::Ready(frame) = Self::register_check(registry, check, false) else {
            unreachable!("observing a keyed position cannot park it")
        };
        frame
    }

    pub(super) fn begin_key_check(
        &self,
        mut frame: DecodedFrame,
        owner: &RouteIdentity,
        ledger: LedgerCall,
    ) -> Result<Arc<KeyCheckResult>, DecodedFrame> {
        let until = Instant::from_std(frame.phase_trace.received_at()) + MAX_WAIT;
        let job = build_job::is_job(&frame);
        let reads_only = frame_access(&frame) == FileAccess::Read;
        let mut registry = self.registry.lock().unwrap();
        if !registry.can_wait(
            &SessionKey::of(owner),
            frame.frame.body.len(),
            job,
            reads_only,
        ) {
            return Err(frame);
        }
        let outcome = Arc::new(KeyCheckResult::default());
        frame.phase_trace.begin_pre_dispatch_wait("step_key_check");
        registry.checks.insert(
            request(&frame.frame),
            KeyCheck {
                frame,
                owner: owner.clone(),
                ledger,
                until,
                job,
                outcome: outcome.clone(),
            },
        );
        self.changed.notify_one();
        Ok(outcome)
    }

    #[cfg(test)]
    pub(super) fn key_checked(
        &self,
        outcome: &KeyCheckResult,
        result: Result<Option<LedgerAdmission>, Response>,
    ) {
        *outcome.0.lock().unwrap() = Some((result, Default::default()));
        self.key_check_finished();
    }

    /// Wakes the gate to read a result already stored in a check's slot.
    pub(super) fn key_check_finished(&self) {
        self.changed.notify_one();
    }

    pub(super) fn owns(&self, request: Request) -> bool {
        let registry = self.registry.lock().unwrap();
        registry.checks.contains_key(&request) || registry.waiters.contains_key(&request)
    }

    #[cfg(test)]
    pub(super) async fn next_ready(&self) -> DecodedFrame {
        self.next_dispatch().await.frame
    }

    pub(super) async fn next_dispatch(&self) -> ReadyFrame {
        use futures_util::StreamExt as _;
        loop {
            let changed = self.changed.notified();
            let (until, mut commands) = {
                let mut registry = self.registry.lock().unwrap();
                let now = Instant::now();
                registry.expire(now);
                if let Some(claim) = registry.replays.pop_front() {
                    return ReadyFrame {
                        frame: claim.request,
                        resume: Resume::Retry,
                    };
                }
                if let Some((&request, _)) = registry
                    .checks
                    .iter()
                    .find(|(_, check)| now >= check.until || check.outcome.is_unread())
                {
                    let mut check = registry
                        .checks
                        .remove(&request)
                        .expect("checked step request");
                    let result = check.outcome.take();
                    let result = result.map(|(result, timing)| {
                        check
                            .frame
                            .phase_trace
                            .note_pre_dispatch_stage("step_key_queue", timing.queue());
                        timing.record(
                            &mut check.frame.phase_trace,
                            "step_key_worker",
                            "step_key_db_slot",
                            "step_key_db_lock",
                        );
                        result
                    });
                    match result {
                        None | Some(Ok(None)) => {}
                        Some(result) => {
                            return ReadyFrame {
                                frame: Self::observe_check(&mut registry, check),
                                resume: Resume::Replay(Box::new(
                                    result.map(|admission| admission.expect("checked ledger row")),
                                )),
                            }
                        }
                    }
                    match Self::register_check(&mut registry, check, true) {
                        Admission::Ready(frame) => {
                            return ReadyFrame {
                                frame,
                                resume: Resume::Allowed,
                            }
                        }
                        Admission::Wait => {
                            #[cfg(test)]
                            self.waiter_added.notify_waiters();
                            continue;
                        }
                        Admission::Invalid(_, _) => unreachable!("registered a validated step"),
                    }
                }
                registry.release_personal_readers(now);
                let ready = registry.waiters.iter().find_map(|(&request, waiter)| {
                    let call = &registry.calls[&request];
                    let access = if waiter.reads_only {
                        FileAccess::Read
                    } else if call.writes {
                        FileAccess::Write
                    } else {
                        FileAccess::Other
                    };
                    registry
                        .release_reason(&call.step, &waiter.earlier, access, waiter.limits, now)
                        .map(|why| (request, why))
                });
                if let Some((request, why)) = ready {
                    // This is the dispatch boundary of the gate. A competing
                    // withdraw can claim only a waiter that is still in the map.
                    let mut waiter = registry
                        .release_waiter(request, now, why)
                        .expect("ready step waiter");
                    registry.calls[&request].tool.phase(BashPhase::Starting);
                    if waiter.job {
                        let key = registry.calls[&request].step.clone();
                        if matches!(why, Reason::Deadline) {
                            registry.note_overtaken(request, &key, &waiter.earlier);
                        }
                        // The step may have been idle for the whole wait. Keep
                        // it, so the calls the job overtook are still followed.
                        registry.steps.get_mut(&key).expect("waiting step").touched = now;
                    }
                    if waiter.job || waiter.reads_only {
                        let held = now.saturating_duration_since(waiter.since);
                        waiter.frame.phase_trace.note_step_wait(held);
                    }
                    let frame = waiter.frame;
                    return ReadyFrame {
                        frame,
                        resume: Resume::Allowed,
                    };
                }
                // Arm the completion waits before reading the deadline so a
                // command that finishes or becomes unobservable wakes the gate.
                let commands = registry.closed_shell_changes();
                let until = registry
                    .waiters
                    .values()
                    .filter_map(|waiter| {
                        if waiter.reads_only {
                            waiter.limits.next_for_reader(now)
                        } else {
                            Some(waiter.limits.next(now))
                        }
                    })
                    .chain(registry.checks.values().map(|check| check.until))
                    .chain(
                        registry
                            .recent
                            .values()
                            .map(|entry| entry.touched + RECENT_IDLE),
                    )
                    .chain(
                        registry
                            .steps
                            .values()
                            .map(|step| step.touched + RECENT_IDLE)
                            // An active step can be kept for a waiting reader past its idle time.
                            .filter(|&until| now < until),
                    )
                    .chain(registry.reader_expiry())
                    .chain(
                        registry
                            .personal_readers
                            .values()
                            .filter_map(|waiter| waiter.next_deadline(now)),
                    )
                    .chain(registry.closed_shell_deadline())
                    .min();
                (until, commands)
            };
            tokio::select! {
                _ = changed => {},
                _ = commands.next(), if !commands.is_empty() => {},
                _ = async {
                    if let Some(until) = until {
                        tokio::time::sleep_until(until).await;
                    } else {
                        std::future::pending::<()>().await;
                    }
                } => {},
            }
        }
    }

    #[cfg(test)]
    pub(super) fn finish(&self, route: RouteChannel, corr: u64) {
        let mut registry = self.registry.lock().unwrap();
        if registry.finish((route, corr), Instant::now(), Reason::Terminal) {
            self.changed.notify_one();
        }
    }

    pub(super) fn handoff(&self, route: RouteChannel, corr: u64) -> bool {
        let mut registry = self.registry.lock().unwrap();
        let request = (route, corr);
        let Some(state) = registry.handoff_state(request) else {
            return false;
        };
        state.handed_off = true;
        let stopped = state.stopped;
        let now = Instant::now();
        registry.writer_left(request, now);
        if stopped && registry.settle(request, now, Reason::Handoff) {
            self.changed.notify_one();
        }
        true
    }

    pub(super) fn terminal_reply(&self, route: RouteChannel, corr: u64) {
        self.reply(route, corr, FrameType::Response);
    }

    pub(super) fn reply(&self, route: RouteChannel, corr: u64, ty: FrameType) {
        let mut registry = self.registry.lock().unwrap();
        let request = (route, corr);
        registry.personal_readers.remove(&request);
        let now = Instant::now();
        // A handed-off call settles when its work stops, not at this reply.
        let handed_off = registry
            .handoff_state(request)
            .is_some_and(|state| state.handed_off);
        let why = if ty == FrameType::Error {
            Reason::Refusal
        } else {
            Reason::Terminal
        };
        if let Some((_, record)) = registry.overtaken.get_mut(&request) {
            record.answered();
        }
        // A reply queued just before close can arrive while the command is still
        // running. Once the route is gone, only the task can report its end.
        if registry.waits_for_closed_shell_end(request) {
            return;
        }
        let changed = if handed_off {
            registry.answer_handoff(request, now)
        } else {
            registry.settle(request, now, why)
        };
        if changed {
            self.changed.notify_one();
        }
    }

    pub(super) fn stopped_after_handoff(&self, route: RouteChannel, corr: u64) {
        let mut registry = self.registry.lock().unwrap();
        let request = (route, corr);
        let Some(state) = registry.handoff_state(request) else {
            return;
        };
        // The completion task can observe the stop before the frame loop
        // records that it took over the reply.
        state.stopped = true;
        let handed_off = state.handed_off;
        if handed_off && registry.settle(request, Instant::now(), Reason::Handoff) {
            self.changed.notify_one();
        }
    }

    pub(super) fn shell_started(
        &self,
        route: RouteChannel,
        corr: u64,
        background: bool,
        task_id: &str,
    ) {
        let mut registry = self.registry.lock().unwrap();
        let request = (route, corr);
        registry.local_shell_started(request, task_id);
        registry.shell_phase(request, BashPhase::Running, Some(task_id));
        if !background {
            return;
        }
        let now = Instant::now();
        let writer_ended = registry.end_writer(request, now, Reason::ShellStart);
        let finished = registry
            .calls
            .get(&request)
            .is_some_and(|call| call.background_shell)
            && registry.finish(request, now, Reason::ShellStart);
        if writer_ended || finished {
            self.changed.notify_one();
        }
    }

    pub(super) fn shell_phase(&self, route: RouteChannel, corr: u64, phase: BashPhase) {
        self.registry
            .lock()
            .unwrap()
            .shell_phase((route, corr), phase, None);
    }

    pub(super) fn cancel(&self, route: RouteChannel, corr: u64) -> Option<RequestFrameMeta> {
        let request = (route, corr);
        let mut registry = self.registry.lock().unwrap();
        let now = Instant::now();
        let frame = if let Some(waiter) = registry.release_waiter(request, now, Reason::Cancelled) {
            registry.finish(request, now, Reason::Cancelled);
            waiter.frame
        } else {
            registry.checks.remove(&request)?.frame
        };
        self.changed.notify_one();
        Some(meta(&frame))
    }

    /// Removes every call of the session that has not left the gate. Take them
    /// before anything of the session is stopped: an ended call settles its
    /// position, and that would start the calls waiting behind it.
    pub(super) fn stop_session(&self, session: &StopKey) -> Vec<StoppedCall> {
        let mut registry = self.registry.lock().unwrap();
        let mut checks: HashMap<_, _> = registry
            .checks
            .iter()
            .map(|(&request, check)| (request, check.outcome.clone()))
            .collect();
        let mut owners = HashMap::new();
        let pending = registry.take_pending(false, Reason::SessionStopped, |owner, request, _| {
            let matches = super::stop_session::key_for_route(owner).as_ref() == Some(session);
            if matches {
                owners.insert(request, owner.clone());
            }
            matches
        });
        drop(registry);
        if !pending.is_empty() {
            self.changed.notify_one();
        }
        pending
            .into_iter()
            .map(|(frame, ledger)| {
                let request = request(&frame.frame);
                StoppedCall {
                    owner: owners.remove(&request).expect("matched step owner"),
                    check: checks.remove(&request),
                    frame,
                    ledger,
                }
            })
            .collect()
    }

    /// The arrival of the oldest waiting code-mode call. The gate knows only
    /// the run's own route, so a stop of the session the run works for cannot
    /// find the call here; it is refused once its owner is resolved.
    pub(super) fn oldest_unresolved_owner(&self) -> Option<u64> {
        self.registry
            .lock()
            .unwrap()
            .waiters
            .values()
            .filter(|waiter| {
                waiter.owner.call_mode == subc_protocol::call_mode::CallMode::Codemode
                    && waiter.owner.run_owner.is_none()
            })
            .map(|waiter| waiter.frame.phase_trace.arrival_order())
            .min()
    }

    /// Take the waiting calls under `key` that a route under `scope` may
    /// withdraw out of the gate.
    pub(super) fn withdraw(
        &self,
        key: &LedgerKey,
        root: &super::ProjectRootId,
        scope: Option<&ScopeIdentity>,
    ) -> Vec<Withdrawal> {
        let mut registry = self.registry.lock().unwrap();
        let custody_key = (root.clone(), key.clone());
        if registry.withdrawing.contains_key(&custody_key) {
            return Vec::new();
        }
        let mut sessions = HashMap::new();
        let mut claims: Vec<_> = registry
            .take_pending(true, Reason::Withdrawn, |owner, request, ledger| {
                let matches = &owner.root == root
                    && ledger.is_some_and(|ledger| {
                        &ledger.key == key
                            && ScopeIdentity::may_withdraw(scope, ledger.scope.as_ref())
                    });
                if matches {
                    sessions.insert(request, SessionKey::of(owner));
                }
                matches
            })
            .into_iter()
            .map(|(request, ledger)| Withdrawal {
                call: ledger.expect("keyed step claim"),
                charge: WaitCharge {
                    session: sessions
                        .remove(&self::request(&request.frame))
                        .expect("claimed session"),
                    bytes: request.frame.body.len(),
                    job: build_job::is_job(&request),
                },
                request,
            })
            .collect();
        if !claims.is_empty() {
            registry.withdrawing.insert(
                custody_key,
                claims.iter().map(|claim| claim.charge.clone()).collect(),
            );
            claims.sort_by_key(|claim| {
                (
                    claim.request.phase_trace.received_at(),
                    claim.request.frame.header.corr,
                )
            });
            self.changed.notify_one();
        }
        claims
    }

    /// A call that waits under `key`, whatever its scope.
    pub(super) fn waiting_call(
        &self,
        key: &LedgerKey,
        root: &super::ProjectRootId,
    ) -> Option<LedgerCall> {
        let registry = self.registry.lock().unwrap();
        let waiters = registry
            .waiters
            .values()
            .filter_map(|waiter| Some((&waiter.owner, waiter.ledger.as_ref()?)));
        let checks = registry
            .checks
            .values()
            .map(|check| (&check.owner, &check.ledger));
        waiters
            .chain(checks)
            .find(|(owner, call)| &owner.root == root && &call.key == key)
            .map(|(_, call)| call.clone())
    }

    pub(super) fn withdrawing(&self, root: &super::ProjectRootId, key: &LedgerKey) -> bool {
        self.registry
            .lock()
            .unwrap()
            .withdrawing
            .contains_key(&(root.clone(), key.clone()))
    }

    pub(super) fn custody_completion(
        self: &Arc<Self>,
        root: &super::ProjectRootId,
        key: &LedgerKey,
    ) -> CustodyCompletion {
        CustodyCompletion {
            order: self.clone(),
            root: root.clone(),
            key: key.clone(),
            replays: Vec::new(),
        }
    }

    fn finish_custody(
        &self,
        root: &super::ProjectRootId,
        key: &LedgerKey,
        replays: Vec<Withdrawal>,
    ) {
        // Custody holds the charge through reliable enqueue. A queued replay
        // keeps it until dequeue, not until the ledger's eventual terminal reply.
        let mut registry = self.registry.lock().unwrap();
        registry.withdrawing.remove(&(root.clone(), key.clone()));
        if !replays.is_empty() {
            registry.replays.extend(replays);
            self.changed.notify_one();
        }
    }

    #[cfg(test)]
    pub(super) fn finish_withdrawal(&self, root: &super::ProjectRootId, key: &LedgerKey) {
        self.finish_custody(root, key, Vec::new());
    }

    #[cfg(test)]
    pub(super) fn is_waiting(&self, route: RouteChannel, corr: u64) -> bool {
        self.registry
            .lock()
            .unwrap()
            .waiters
            .contains_key(&(route, corr))
    }

    #[cfg(test)]
    pub(super) async fn wait_for_waiter(&self, route: RouteChannel, corr: u64) {
        loop {
            let added = self.waiter_added.notified();
            if self.is_waiting(route, corr) {
                return;
            }
            added.await;
        }
    }

    pub(super) fn clear(&self) {
        let mut registry = self.registry.lock().unwrap();
        let now = Instant::now();
        for request in registry.waiters.keys().copied().collect::<Vec<_>>() {
            registry.release_waiter(request, now, Reason::ConnectionClosed);
        }
        *registry = Registry::default();
    }

    pub(super) fn close_route(&self, route: RouteChannel) -> Result<Vec<Frame>, SubcError> {
        let mut registry = self.registry.lock().unwrap();
        registry
            .personal_readers
            .retain(|request, _| request.0 != route);
        // A handed-off call keeps running after its route closes, so its
        // position still waits for its work to stop. Dropping the others does
        // not finish their positions on a settlement from before they arrived.
        let forgotten: Vec<_> = registry
            .unrecorded
            .iter()
            .filter(|(request, entry)| request.0 == route && !entry.handoff.handed_off)
            .map(|(_, entry)| (entry.step.clone(), entry.index))
            .collect();
        registry
            .unrecorded
            .retain(|request, entry| request.0 != route || entry.handoff.handed_off);
        for (request, (_, record)) in &mut registry.overtaken {
            if request.0 == route {
                record.answered();
            }
        }
        let now = Instant::now();
        registry.close_writers(route, now);
        for (step, index) in forgotten {
            registry.observe_position(&step, index, now, Reason::Forgotten);
        }
        let frames = registry.take_pending(false, Reason::RouteClosed, |_, request, _| {
            request.0 == route
        });
        registry.close_shells(route, now);
        drop(registry);
        self.changed.notify_one();
        frames
            .into_iter()
            .map(|(frame, _)| {
                queued_call::released_frame(route, frame.frame.header.corr, meta(&frame))
            })
            .collect()
    }

    pub(super) fn end_scope(&self, stamp: &subc_protocol::scope::ScopeStamp) -> Vec<Frame> {
        let stamp = super::scope_describe::stamp_key(stamp);
        let frames =
            self.registry
                .lock()
                .unwrap()
                .take_pending(false, Reason::ScopeEnded, |owner, _, _| {
                    owner
                        .scope
                        .as_ref()
                        .map(super::scope_describe::stamp_key)
                        .as_ref()
                        == Some(&stamp)
                });
        self.changed.notify_one();
        frames
            .into_iter()
            .map(|(frame, ledger)| match ledger {
                Some(ledger) => not_started(&frame, &ledger.key, "scope_ended"),
                None => {
                    let (route, corr) = request(&frame.frame);
                    queued_call::cancelled_frame(route, corr, meta(&frame))
                        .expect("valid cancelled reply")
                }
            })
            .collect()
    }

    pub(super) fn drain(&self) -> Result<Vec<Frame>, SubcError> {
        let frames =
            self.registry
                .lock()
                .unwrap()
                .take_pending(false, Reason::Draining, |_, _, _| true);
        self.changed.notify_one();
        frames
            .into_iter()
            .map(|(frame, _)| {
                let name = frame
                    .body()
                    .ok()
                    .and_then(|body| body.get("name"))
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                queued_call::AdmissionWait::from_decoded(&frame, name).draining_frame()
            })
            .collect()
    }
}

/// The message and position a malformed step still names, when both are
/// readable, so the refusal can settle that position for later calls.
fn claimed_position(body: &Value) -> Option<(String, u32)> {
    let step = body.get(call::STEP_FIELD)?;
    let message_id = step.get("message_id")?.as_str()?;
    call::validate_call_key(message_id).ok()?;
    let index = u32::try_from(step.get("index")?.as_u64()?).ok()?;
    Some((message_id.to_owned(), index))
}

fn meta(frame: &DecodedFrame) -> RequestFrameMeta {
    RequestFrameMeta {
        ver: frame.frame.header.ver,
        flags: frame.frame.header.flags,
        deadline: None,
    }
}

pub(super) fn not_started(frame: &DecodedFrame, key: &LedgerKey, reason: &str) -> Frame {
    let header = &frame.frame.header;
    let recorded = crate::db::call_ledger::not_started(key, reason);
    Frame::build_with_version(
        header.ver,
        recorded.ty,
        header.flags,
        header.channel,
        header.epoch,
        header.corr,
        recorded.body,
    )
    .expect("bounded not_started reply uses the withdrawn call's header")
}
