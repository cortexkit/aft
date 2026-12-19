//! Admission ordering for model calls on the tool-provider route.

use super::tool_provider::RouteRole;
use super::{
    queued_call, route_key, DecodedFrame, RequestFrameMeta, RouteChannel, RouteIdentity, SubcError,
};
use crate::db::call_ledger::{Admission as LedgerAdmission, Key as LedgerKey, ScopeIdentity};
use crate::protocol::Response;
use cortexkit_role_tool_provider::call::{self, CallStep};
use serde_json::Value;
use std::collections::{BTreeSet, HashMap, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use subc_protocol::{ErrorBody, Frame};
use tokio::sync::Notify;
use tokio::time::Instant;

#[cfg(test)]
mod tests;

const MAX_WAIT: Duration = Duration::from_secs(2);
const RECENT_IDLE: Duration = Duration::from_secs(60);
// Overflow falls back to no-step behavior, without refusing a tool call.
const ACTIVE_STEPS_PER_SESSION: usize = 64;
const ACTIVE_STEPS: usize = 512;
const ACTIVE_CALLS_PER_SESSION: usize = 256;
const ACTIVE_CALLS: usize = 2048;
const WAITERS_PER_SESSION: usize = 16;
const WAITERS: usize = 128;
const WAITER_BYTES_PER_SESSION: usize = 8 * 1024 * 1024;
const WAITER_BYTES: usize = 32 * 1024 * 1024;
const RECENT_STEPS_PER_SESSION: usize = 32;
const RECENT_STEPS: usize = 512;
const RECENT_POSITIONS: usize = 1024;

fn changes_files(name: &str, args: &Value) -> Option<bool> {
    Some(match crate::tool_gate::canonical_tool_name(name)? {
        "edit" | "write" | "apply_patch" | "aft_delete" | "aft_move" | "bash" | "powershell" => {
            true
        }
        "ast_grep_replace" => args.get("dryRun").and_then(Value::as_bool) != Some(true),
        "aft_safety" => matches!(
            args.get("op").and_then(Value::as_str),
            Some("undo" | "restore")
        ),
        "read" | "grep" | "glob" | "aft_search" | "aft_outline" | "aft_zoom" | "aft_callgraph"
        | "aft_inspect" | "aft_conflicts" | "ast_grep_search" | "bash_status" | "bash_watch"
        | "bash_kill" | "bash_write" => false,
        _ => return None,
    })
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
}

struct Step {
    active: HashMap<u32, Position>,
    finished: BTreeSet<u32>,
    touched: Instant,
}

struct Recent {
    finished: BTreeSet<u32>,
    touched: Instant,
}

struct Call {
    step: StepKey,
    index: u32,
    writes: bool,
    background_shell: bool,
    handed_off: bool,
    stopped: bool,
    gate_checked: bool,
}

struct Waiter {
    frame: DecodedFrame,
    earlier: Vec<u32>,
    until: Instant,
    owner: RouteIdentity,
    ledger: Option<LedgerCall>,
}

#[derive(Clone)]
pub(super) struct LedgerCall {
    pub key: LedgerKey,
    pub digest: String,
    pub scope: Option<ScopeIdentity>,
}

struct KeyCheck {
    frame: DecodedFrame,
    owner: RouteIdentity,
    ledger: LedgerCall,
    until: Instant,
    outcome: Arc<KeyCheckResult>,
}

#[derive(Default)]
pub(super) struct KeyCheckResult(Mutex<Option<CheckedKey>>);

impl KeyCheckResult {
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
    pub digest: String,
    pub request: DecodedFrame,
    charge: WaitCharge,
}

#[derive(Clone)]
struct WaitCharge {
    session: SessionKey,
    bytes: usize,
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

#[derive(Default)]
struct Registry {
    steps: HashMap<StepKey, Step>,
    recent: HashMap<StepKey, Recent>,
    calls: HashMap<Request, Call>,
    waiters: HashMap<Request, Waiter>,
    checks: HashMap<Request, KeyCheck>,
    replays: VecDeque<Withdrawal>,
    withdrawing: HashMap<(super::ProjectRootId, LedgerKey), Vec<WaitCharge>>,
}

impl Step {
    fn ready(&self, earlier: &[u32], writes: bool) -> bool {
        earlier.iter().all(|index| match self.active.get(index) {
            Some(position) => !writes && position.writers == 0,
            // Until the earlier call arrives we cannot tell whether it writes.
            None => self.finished.contains(index),
        })
    }
}

impl Registry {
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

    fn can_wait(&self, session: &SessionKey, size: usize) -> bool {
        let in_custody: usize = self.withdrawing.values().map(Vec::len).sum();
        if self.waiters.len() + self.checks.len() + self.replays.len() + in_custody >= WAITERS
            || size > WAITER_BYTES_PER_SESSION
        {
            return false;
        }
        let (mut count, mut local_bytes, mut total_bytes) = (0, size, size);
        for (request, waiter) in &self.waiters {
            let bytes = waiter.frame.frame.body.len();
            total_bytes += bytes;
            if &self.calls[request].step.0 == session {
                count += 1;
                local_bytes += bytes;
            }
        }
        for check in self.checks.values() {
            let bytes = check.frame.frame.body.len();
            total_bytes += bytes;
            if &SessionKey::of(&check.owner) == session {
                count += 1;
                local_bytes += bytes;
            }
        }
        for charge in self
            .withdrawing
            .values()
            .flatten()
            .chain(self.replays.iter().map(|claim| &claim.charge))
        {
            total_bytes += charge.bytes;
            if &charge.session == session {
                count += 1;
                local_bytes += charge.bytes;
            }
        }
        count < WAITERS_PER_SESSION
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
        self.recent
            .retain(|_, entry| now - entry.touched < RECENT_IDLE);
        // Some long-lived calls hand their result back on a different route.
        // Forget stale observations, but leave a queued request to its own
        // dispatch deadline even if the frame loop was suspended.
        let count = self.steps.len();
        self.steps.retain(|key, step| {
            now - step.touched < RECENT_IDLE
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
        shrink_sparse(&mut self.recent);
        shrink_sparse(&mut self.checks);
        shrink_sparse(&mut self.withdrawing);
        if self.replays.capacity() > 64 && self.replays.capacity() / 4 > self.replays.len() {
            self.replays.shrink_to((self.replays.len() * 2).max(16));
        }
    }

    fn finish(&mut self, request: Request, now: Instant) -> bool {
        let Some(call) = self.calls.remove(&request) else {
            return false;
        };
        self.waiters.remove(&request);
        let step = self.steps.get_mut(&call.step).expect("registered step");
        step.touched = now;
        let position = step
            .active
            .get_mut(&call.index)
            .expect("registered position");
        position.calls -= 1;
        position.writers -= usize::from(call.writes);
        if position.calls == 0 {
            step.active.remove(&call.index);
            step.finished.insert(call.index);
            if step.finished.len() > RECENT_POSITIONS {
                step.finished.pop_first();
            }
        }
        if step.active.is_empty() {
            let step = self.steps.remove(&call.step).expect("registered step");
            // A follower already in transit may not have seen the reply yet.
            self.remember(
                call.step,
                Recent {
                    finished: step.finished,
                    touched: now,
                },
            );
        }
        true
    }

    fn remove_waiter(&mut self, request: Request) -> Option<Waiter> {
        let waiter = self.waiters.remove(&request)?;
        self.finish(request, Instant::now());
        Some(waiter)
    }

    fn take_pending(
        &mut self,
        keep_position: bool,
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
            let waiter = if keep_position {
                self.waiters.remove(&request)
            } else {
                self.remove_waiter(request)
            }
            .expect("claimed step waiter");
            if keep_position {
                self.calls
                    .get_mut(&request)
                    .expect("claimed step position")
                    .gate_checked = false;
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
        let step = match call::step(body) {
            Ok(Some(step)) => step,
            Ok(None) => return Admission::Ready(frame),
            Err(error) => return Admission::Invalid(frame, error),
        };
        let args = body.get("arguments").unwrap_or(&Value::Null);
        let writes = changes_files(name, args).unwrap_or(false);
        let background_shell =
            matches!(name, "bash" | "powershell") && shell_starts_in_background(args);
        // Keyed calls are ordered only after normal admission validation and
        // a durable check that there is no existing execution to replay.
        if body.get("call_key").is_some() {
            return Admission::Ready(frame);
        }
        let admission = Self::register(
            &mut self.registry.lock().unwrap(),
            frame,
            owner,
            step,
            writes,
            background_shell,
            None,
            true,
        );
        self.changed.notify_one();
        admission
    }

    fn register(
        registry: &mut Registry,
        mut frame: DecodedFrame,
        owner: &RouteIdentity,
        step: CallStep,
        writes: bool,
        background_shell: bool,
        ledger: Option<LedgerCall>,
        gate: bool,
    ) -> Admission {
        let request = request(&frame.frame);
        let now = Instant::now();
        let until = Instant::from_std(frame.phase_trace.received_at()) + MAX_WAIT;
        registry.expire(now);
        let existing = registry.calls.get(&request);
        if existing.is_some_and(|call| call.gate_checked || !gate) {
            return Admission::Ready(frame);
        }
        let key = StepKey(SessionKey::of(owner), step.message_id);
        let earlier: Vec<_> = step
            .earlier
            .into_iter()
            .filter(|index| step.done.binary_search(index).is_err())
            .collect();
        let ready = !gate
            || now >= until
            || registry.steps.get(&key).map_or_else(
                || {
                    earlier.iter().all(|index| {
                        registry
                            .recent
                            .get(&key)
                            .is_some_and(|recent| recent.finished.contains(index))
                    })
                },
                |active| active.ready(&earlier, writes),
            );
        if (existing.is_none() && !registry.can_track(&key))
            || (!ready && !registry.can_wait(&key.0, frame.frame.body.len()))
        {
            return Admission::Ready(frame);
        }
        let recent = registry.recent.remove(&key);
        let active = registry.steps.entry(key.clone()).or_insert_with(|| Step {
            finished: recent.map_or_else(BTreeSet::new, |recent| recent.finished),
            active: HashMap::new(),
            touched: now,
        });
        active.touched = now;
        if let Some(call) = registry.calls.get_mut(&request) {
            call.gate_checked = gate;
            call.background_shell = background_shell;
        } else {
            let position = active.active.entry(step.index).or_default();
            position.calls += 1;
            position.writers += usize::from(writes);
            registry.calls.insert(
                request,
                Call {
                    step: key,
                    index: step.index,
                    writes,
                    background_shell,
                    handed_off: false,
                    stopped: false,
                    gate_checked: gate,
                },
            );
        }
        let admission = if ready {
            Admission::Ready(frame)
        } else {
            frame.phase_trace.begin_pre_dispatch_wait("step_order");
            registry.waiters.insert(
                request,
                Waiter {
                    frame,
                    earlier,
                    until,
                    owner: owner.clone(),
                    ledger,
                },
            );
            Admission::Wait
        };
        admission
    }

    fn register_check(registry: &mut Registry, check: KeyCheck, gate: bool) -> Admission {
        let body = check.frame.body().expect("validated tool call");
        let step = call::step(body)
            .expect("validated step")
            .expect("keyed step");
        let name = body["name"].as_str().unwrap_or_default();
        let args = body.get("arguments").unwrap_or(&Value::Null);
        let writes = changes_files(name, args).unwrap_or(false);
        let background =
            gate && matches!(name, "bash" | "powershell") && shell_starts_in_background(args);
        Self::register(
            registry,
            check.frame,
            &check.owner,
            step,
            writes,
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
        let mut registry = self.registry.lock().unwrap();
        if !registry.can_wait(&SessionKey::of(owner), frame.frame.body.len()) {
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
        self.key_checked_with_timing(outcome, (result, Default::default()));
    }

    pub(super) fn key_checked_with_timing(&self, outcome: &KeyCheckResult, result: CheckedKey) {
        *outcome.0.lock().unwrap() = Some(result);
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
        loop {
            let changed = self.changed.notified();
            let until = {
                let mut registry = self.registry.lock().unwrap();
                let now = Instant::now();
                registry.expire(now);
                if let Some(claim) = registry.replays.pop_front() {
                    return ReadyFrame {
                        frame: claim.request,
                        resume: Resume::Retry,
                    };
                }
                if let Some((&request, _)) = registry.checks.iter().find(|(_, check)| {
                    now >= check.until || check.outcome.0.lock().unwrap().is_some()
                }) {
                    let mut check = registry
                        .checks
                        .remove(&request)
                        .expect("checked step request");
                    let result = check.outcome.0.lock().unwrap().take();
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
                let ready = registry.waiters.iter().find_map(|(&request, waiter)| {
                    let call = &registry.calls[&request];
                    (now >= waiter.until
                        || registry.steps[&call.step].ready(&waiter.earlier, call.writes))
                    .then_some(request)
                });
                if let Some(request) = ready {
                    // This is the dispatch boundary of the gate. A competing
                    // withdraw can claim only a waiter that is still in the map.
                    let frame = registry
                        .waiters
                        .remove(&request)
                        .expect("ready step waiter")
                        .frame;
                    return ReadyFrame {
                        frame,
                        resume: Resume::Allowed,
                    };
                }
                registry
                    .waiters
                    .values()
                    .map(|waiter| waiter.until)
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
                            .map(|step| step.touched + RECENT_IDLE),
                    )
                    .min()
            };
            if let Some(until) = until {
                tokio::select! {
                    _ = changed => {},
                    _ = tokio::time::sleep_until(until) => {},
                }
            } else {
                changed.await;
            }
        }
    }

    #[cfg(test)]
    pub(super) fn finish(&self, route: RouteChannel, corr: u64) {
        let mut registry = self.registry.lock().unwrap();
        if registry.finish((route, corr), Instant::now()) {
            self.changed.notify_one();
        }
    }

    pub(super) fn handoff(&self, route: RouteChannel, corr: u64) -> bool {
        let mut registry = self.registry.lock().unwrap();
        let request = (route, corr);
        let Some(call) = registry.calls.get_mut(&request) else {
            return false;
        };
        call.handed_off = true;
        if call.stopped && registry.finish(request, Instant::now()) {
            self.changed.notify_one();
        }
        true
    }

    pub(super) fn terminal_reply(&self, route: RouteChannel, corr: u64) {
        self.finish_if(route, corr, |call| !call.handed_off);
    }

    pub(super) fn stopped_after_handoff(&self, route: RouteChannel, corr: u64) {
        let mut registry = self.registry.lock().unwrap();
        let request = (route, corr);
        let Some(call) = registry.calls.get_mut(&request) else {
            return;
        };
        // The completion task can observe the stop before the frame loop
        // records that it took over the reply.
        call.stopped = true;
        if call.handed_off && registry.finish(request, Instant::now()) {
            self.changed.notify_one();
        }
    }

    fn finish_if(&self, route: RouteChannel, corr: u64, matches: impl FnOnce(&Call) -> bool) {
        let mut registry = self.registry.lock().unwrap();
        let request = (route, corr);
        if registry.calls.get(&request).is_some_and(matches)
            && registry.finish(request, Instant::now())
        {
            self.changed.notify_one();
        }
    }

    pub(super) fn shell_started(&self, route: RouteChannel, corr: u64) {
        self.finish_if(route, corr, |call| call.background_shell);
    }

    pub(super) fn cancel(&self, route: RouteChannel, corr: u64) -> Option<RequestFrameMeta> {
        let request = (route, corr);
        let mut registry = self.registry.lock().unwrap();
        let frame = registry
            .remove_waiter(request)
            .map(|w| w.frame)
            .or_else(|| registry.checks.remove(&request).map(|c| c.frame))?;
        self.changed.notify_one();
        Some(meta(&frame))
    }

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
            .take_pending(true, |owner, request, ledger| {
                let matches = &owner.root == root
                    && ledger
                        .is_some_and(|ledger| &ledger.key == key && ledger.scope.as_ref() == scope);
                if matches {
                    sessions.insert(request, SessionKey::of(owner));
                }
                matches
            })
            .into_iter()
            .map(|(request, ledger)| Withdrawal {
                digest: ledger.expect("keyed step claim").digest,
                charge: WaitCharge {
                    session: sessions
                        .remove(&self::request(&request.frame))
                        .expect("claimed session"),
                    bytes: request.frame.body.len(),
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
        *self.registry.lock().unwrap() = Registry::default();
    }

    pub(super) fn close_route(&self, route: RouteChannel) -> Result<Vec<Frame>, SubcError> {
        let frames = self
            .registry
            .lock()
            .unwrap()
            .take_pending(false, |_, request, _| request.0 == route);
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
        let frames = self
            .registry
            .lock()
            .unwrap()
            .take_pending(false, |owner, _, _| {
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
        let frames = self
            .registry
            .lock()
            .unwrap()
            .take_pending(false, |_, _, _| true);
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
