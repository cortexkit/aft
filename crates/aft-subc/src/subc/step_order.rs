//! Admission ordering for model calls on the tool-provider route.

use super::tool_provider::RouteRole;
use super::{
    queued_call, route_key, DecodedFrame, RequestFrameMeta, RouteChannel, RouteIdentity, SubcError,
};
use crate::db::call_ledger::Key as LedgerKey;
use cortexkit_role_tool_provider::call::{self, CallStep};
use serde_json::Value;
use std::collections::{BTreeSet, HashMap};
use std::sync::Mutex;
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
        "edit" | "write" | "apply_patch" | "aft_delete" | "aft_move" | "aft_import" | "bash"
        | "powershell" => true,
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
}

struct Waiter {
    frame: DecodedFrame,
    earlier: Vec<u32>,
    until: Instant,
    owner: RouteIdentity,
    ledger_key: Option<LedgerKey>,
}

#[derive(Default)]
struct Registry {
    steps: HashMap<StepKey, Step>,
    recent: HashMap<StepKey, Recent>,
    calls: HashMap<Request, Call>,
    waiters: HashMap<Request, Waiter>,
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
        if self.waiters.len() >= WAITERS || size > WAITER_BYTES_PER_SESSION {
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
}

pub(super) enum Admission {
    Ready(DecodedFrame),
    Wait,
    Invalid(DecodedFrame, ErrorBody),
}

impl StepOrder {
    pub(super) fn admit(
        &self,
        frame: DecodedFrame,
        owner: Option<&RouteIdentity>,
        live_key: impl FnOnce(&LedgerKey) -> bool,
    ) -> Admission {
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
        let ledger_key = body
            .get("call_key")
            .and_then(Value::as_str)
            .filter(|key| call::validate_call_key(key).is_ok())
            .map(|key| super::tool_provider::LedgerEdge::key(owner, key));
        // A retransmission observes the original call's ledger result. It
        // cannot hold up that call or become a new execution in the step.
        if ledger_key.as_ref().is_some_and(live_key) {
            return Admission::Ready(frame);
        }
        self.register(frame, owner, step, writes, background_shell, ledger_key)
    }

    fn register(
        &self,
        frame: DecodedFrame,
        owner: &RouteIdentity,
        step: CallStep,
        writes: bool,
        background_shell: bool,
        ledger_key: Option<LedgerKey>,
    ) -> Admission {
        let request = request(&frame.frame);
        let now = Instant::now();
        let until = Instant::from_std(frame.phase_trace.received_at()) + MAX_WAIT;
        let mut registry = self.registry.lock().unwrap();
        if registry.calls.contains_key(&request) {
            return Admission::Ready(frame);
        }
        registry.expire(now);
        let key = StepKey(SessionKey::of(owner), step.message_id);
        let earlier: Vec<_> = step
            .earlier
            .into_iter()
            .filter(|index| step.done.binary_search(index).is_err())
            .collect();
        let ready = now >= until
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
        if !registry.can_track(&key)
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
            },
        );
        let admission = if ready {
            Admission::Ready(frame)
        } else {
            registry.waiters.insert(
                request,
                Waiter {
                    frame,
                    earlier,
                    until,
                    owner: owner.clone(),
                    ledger_key,
                },
            );
            Admission::Wait
        };
        // Arrival alone is enough to release a read waiting on another read.
        self.changed.notify_one();
        admission
    }

    pub(super) async fn next_ready(&self) -> DecodedFrame {
        loop {
            let changed = self.changed.notified();
            let until = {
                let mut registry = self.registry.lock().unwrap();
                let now = Instant::now();
                registry.expire(now);
                let ready = registry.waiters.iter().find_map(|(&request, waiter)| {
                    let call = &registry.calls[&request];
                    (now >= waiter.until
                        || registry.steps[&call.step].ready(&waiter.earlier, call.writes))
                    .then_some(request)
                });
                if let Some(request) = ready {
                    // This is the dispatch boundary of the gate. A competing
                    // withdraw can claim only a waiter that is still in the map.
                    return registry
                        .waiters
                        .remove(&request)
                        .expect("ready step waiter")
                        .frame;
                }
                registry
                    .waiters
                    .values()
                    .map(|waiter| waiter.until)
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

    pub(super) fn finish(&self, route: RouteChannel, corr: u64) {
        let mut registry = self.registry.lock().unwrap();
        if registry.finish((route, corr), Instant::now()) {
            self.changed.notify_one();
        }
    }

    pub(super) fn shell_started(&self, route: RouteChannel, corr: u64) {
        let mut registry = self.registry.lock().unwrap();
        let request = (route, corr);
        if registry
            .calls
            .get(&request)
            .is_some_and(|call| call.background_shell)
        {
            registry.finish(request, Instant::now());
            self.changed.notify_one();
        }
    }

    pub(super) fn cancel(&self, route: RouteChannel, corr: u64) -> Option<RequestFrameMeta> {
        let waiter = self.registry.lock().unwrap().remove_waiter((route, corr))?;
        self.changed.notify_one();
        Some(waiter.meta())
    }

    pub(super) fn withdraw(&self, key: &LedgerKey, owner: &RouteIdentity) -> Vec<Frame> {
        let mut registry = self.registry.lock().unwrap();
        let scope = owner.scope.as_ref().map(super::scope_describe::stamp_key);
        let requests: Vec<_> = registry
            .waiters
            .iter()
            .filter_map(|(&request, waiter)| {
                (waiter.ledger_key.as_ref() == Some(key)
                    && waiter
                        .owner
                        .scope
                        .as_ref()
                        .map(super::scope_describe::stamp_key)
                        == scope)
                    .then_some(request)
            })
            .collect();
        let frames: Vec<_> = requests
            .into_iter()
            .map(|request| {
                registry
                    .remove_waiter(request)
                    .expect("withdrawn step waiter")
                    .not_started(key, "withdrawn")
            })
            .collect();
        if !frames.is_empty() {
            self.changed.notify_one();
        }
        frames
    }

    #[cfg(test)]
    pub(super) fn is_waiting(&self, route: RouteChannel, corr: u64) -> bool {
        self.registry
            .lock()
            .unwrap()
            .waiters
            .contains_key(&(route, corr))
    }

    pub(super) fn clear(&self) {
        *self.registry.lock().unwrap() = Registry::default();
    }

    pub(super) fn close_route(&self, route: RouteChannel) -> Result<Vec<Frame>, SubcError> {
        let mut registry = self.registry.lock().unwrap();
        let requests: Vec<_> = registry
            .waiters
            .keys()
            .filter(|(channel, _)| *channel == route)
            .copied()
            .collect();
        let mut frames = Vec::new();
        for request in requests {
            let waiter = registry
                .remove_waiter(request)
                .expect("closed route step waiter");
            frames.push(queued_call::released_frame(
                route,
                request.1,
                waiter.meta(),
            )?);
        }
        self.changed.notify_one();
        Ok(frames)
    }

    pub(super) fn end_scope(&self, stamp: &subc_protocol::scope::ScopeStamp) -> Vec<Frame> {
        let mut registry = self.registry.lock().unwrap();
        let stamp = super::scope_describe::stamp_key(stamp);
        let requests: Vec<_> = registry
            .waiters
            .iter()
            .filter_map(|(&request, waiter)| {
                (waiter
                    .owner
                    .scope
                    .as_ref()
                    .map(super::scope_describe::stamp_key)
                    .as_ref()
                    == Some(&stamp))
                .then_some(request)
            })
            .collect();
        let mut frames = Vec::new();
        for request in requests {
            let waiter = registry.remove_waiter(request).expect("ended step waiter");
            frames.push(match waiter.ledger_key.as_ref() {
                Some(key) => waiter.not_started(key, "scope_ended"),
                None => queued_call::cancelled_frame(request.0, request.1, waiter.meta())
                    .expect("valid cancelled reply"),
            });
        }
        self.changed.notify_one();
        frames
    }

    pub(super) fn drain(&self) -> Result<Vec<Frame>, SubcError> {
        let mut registry = self.registry.lock().unwrap();
        let requests: Vec<_> = registry.waiters.keys().copied().collect();
        let mut frames = Vec::new();
        for request in requests {
            let waiter = registry
                .remove_waiter(request)
                .expect("drained step waiter");
            let name = waiter
                .frame
                .body()
                .ok()
                .and_then(|body| body.get("name"))
                .and_then(Value::as_str)
                .unwrap_or_default();
            frames.push(
                queued_call::AdmissionWait::from_decoded(&waiter.frame, name).draining_frame()?,
            );
        }
        self.changed.notify_one();
        Ok(frames)
    }
}

impl Waiter {
    fn meta(&self) -> RequestFrameMeta {
        RequestFrameMeta {
            ver: self.frame.frame.header.ver,
            flags: self.frame.frame.header.flags,
            deadline: None,
        }
    }

    fn not_started(&self, key: &LedgerKey, reason: &str) -> Frame {
        let header = &self.frame.frame.header;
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
}
