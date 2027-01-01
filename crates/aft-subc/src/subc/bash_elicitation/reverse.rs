//! Correlation and reply routing for questions whose continuation is an async task.

use super::*;
use std::sync::{atomic::AtomicU64, LazyLock, Mutex};

type Allows = fn(&[u8]) -> bool;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(in crate::subc) enum Answer {
    Allowed,
    DeniedByRule,
    Refused,
}

struct Pending {
    writer: WriterSender,
    answer: oneshot::Sender<Answer>,
    allows: Allows,
    personal_call: Option<PersonalCall>,
}

pub(in crate::subc) struct PersonalCall {
    pub(in crate::subc) corr: u64,
    pub(in crate::subc) final_question: Option<ActiveToolCalls>,
    pub(in crate::subc) expires_at: tokio::time::Instant,
    pub(in crate::subc) denied_by_rule: Allows,
}

// The frame-loop bash questions allocate upwards from 1. Task-owned questions
// share the disjoint range, and also check the writer's connection on replies.
static NEXT: AtomicU64 = AtomicU64::new(1 << 63);
static PENDING: LazyLock<Mutex<HashMap<ReverseCorrKey, Pending>>> = LazyLock::new(Default::default);

pub(in crate::subc) struct Registration(pub(in crate::subc) ReverseCorrKey);

impl Drop for Registration {
    fn drop(&mut self) {
        PENDING
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&self.0);
    }
}

pub(in crate::subc) fn register(
    writer: &WriterSender,
    route: RouteChannel,
    allows: Allows,
    personal_call: Option<PersonalCall>,
) -> (Registration, oneshot::Receiver<Answer>) {
    let key = ReverseCorrKey {
        route,
        corr: NEXT.fetch_add(1, Ordering::Relaxed),
    };
    let (answer, received) = oneshot::channel();
    PENDING.lock().unwrap_or_else(|e| e.into_inner()).insert(
        key,
        Pending {
            writer: writer.clone(),
            answer,
            allows,
            personal_call,
        },
    );
    (Registration(key), received)
}

pub(in crate::subc) fn reply(writer: &WriterSender, frame: &Frame) -> bool {
    let key = ReverseCorrKey {
        route: route_key(frame.header.channel, frame.header.epoch),
        corr: frame.header.corr,
    };
    let mut pending = PENDING.lock().unwrap_or_else(|e| e.into_inner());
    if !pending
        .get(&key)
        .is_some_and(|p| p.writer.same_channel(writer))
    {
        return false;
    }
    if pending[&key]
        .personal_call
        .as_ref()
        .is_some_and(|call| tokio::time::Instant::now() >= call.expires_at)
    {
        // Let the waiting task withdraw its expired question with the same corr.
        return true;
    }
    let pending = pending.remove(&key).expect("checked under the same lock");
    let response = frame.header.ty == FrameType::Response;
    let answer = if response && (pending.allows)(&frame.body) {
        Answer::Allowed
    } else if response
        && pending
            .personal_call
            .as_ref()
            .is_some_and(|call| (call.denied_by_rule)(&frame.body))
    {
        Answer::DeniedByRule
    } else {
        Answer::Refused
    };
    if answer == Answer::Allowed {
        if let Some(call) = pending.personal_call {
            if let Some(active) = call.final_question {
                let mut active = active.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(entry) = active.get_mut(&(key.route, call.corr)) {
                    entry.detach_policy = RouteDetachPolicy::PersonalApproved;
                }
            }
        }
    }
    let _ = pending.answer.send(answer);
    true
}

pub(in crate::subc) fn cancel_call(writer: &WriterSender, route: RouteChannel, corr: u64) {
    PENDING
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .retain(|key, pending| {
            key.route != route
                || pending.personal_call.as_ref().map(|call| call.corr) != Some(corr)
                || !pending.writer.same_channel(writer)
        });
}

/// Stop and reply both claim the pending entry before touching the active call.
/// Dropping the sender wakes the question task to withdraw the question, but
/// only the stop path can answer the tool request once it removes the call.
pub(in crate::subc) fn stop_personal_questions(
    writer: &WriterSender,
    active: &ActiveToolCalls,
    session: &cortexkit_role_tool_provider::stop_session::SessionKey,
) -> Vec<(RouteChannel, u64, RequestFrameMeta)> {
    let mut pending = PENDING.lock().unwrap_or_else(|e| e.into_inner());
    let mut active = active.lock().unwrap_or_else(|e| e.into_inner());
    let mut stopped = Vec::new();
    pending.retain(|key, question| {
        let Some(call) = &question.personal_call else {
            return true;
        };
        let request = (key.route, call.corr);
        if !question.writer.same_channel(writer)
            || !active
                .get(&request)
                .is_some_and(|call| !call.answering && call.stop_key.as_ref() == Some(session))
        {
            return true;
        }
        let call = active
            .remove(&request)
            .expect("claimed under the active call lock");
        stopped.push((request.0, request.1, call.request));
        false
    });
    stopped
}
