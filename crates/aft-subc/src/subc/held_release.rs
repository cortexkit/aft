//! The durable half of `tool.yield` for a call that already sent a held reply.

use super::call_yield::{self, NotYieldable, YieldAnswer};
use super::{DispatchPathMetrics, RouteIdentity};
use crate::context::Executor;
use crate::db::call_ledger::{self as ledger, HeldReleaseTarget};
use serde_json::json;
use std::sync::Arc;
use subc_protocol::FrameType;
use tokio::sync::oneshot;

pub(super) async fn try_release(
    executor: Arc<Executor>,
    identity: RouteIdentity,
    metrics: Arc<DispatchPathMetrics>,
    key: ledger::Key,
    handoff: bool,
) -> YieldAnswer {
    match tokio::task::spawn_blocking(move || begin(&executor, &identity, &metrics, key, handoff))
        .await
    {
        Ok(Ok(Release::Answer(answer))) => answer,
        Ok(Ok(Release::Watch(rx))) => rx.await.unwrap_or(YieldAnswer::UnknownCall),
        Ok(Err(error)) => unavailable(error),
        Err(error) => unavailable(error),
    }
}

enum Release {
    Answer(YieldAnswer),
    Watch(oneshot::Receiver<YieldAnswer>),
}

impl From<YieldAnswer> for Release {
    fn from(answer: YieldAnswer) -> Self {
        Self::Answer(answer)
    }
}

fn begin(
    executor: &Executor,
    identity: &RouteIdentity,
    metrics: &DispatchPathMetrics,
    key: ledger::Key,
    handoff: bool,
) -> Result<Release, String> {
    let Some(stamp) = identity.scope.as_ref() else {
        return Ok(YieldAnswer::UnknownCall.into());
    };
    let scope = super::tool_provider::ledger_scope(stamp);
    let Some(ctx) = executor.actor_context(&identity.root) else {
        return Ok(YieldAnswer::UnknownCall.into());
    };
    let Some(db) = ctx.db() else {
        return Ok(YieldAnswer::UnknownCall.into());
    };
    let target = {
        let conn = db.lock().map_err(|e| e.to_string())?;
        ledger::held_release_target(&conn, &key, &scope).map_err(|e| e.to_string())?
    };
    let Some(target) = target else {
        return Ok(YieldAnswer::UnknownCall.into());
    };
    if !handoff {
        return Ok(YieldAnswer::NotYieldable(NotYieldable::Reason).into());
    }
    if let Some(reason) = call_yield::route_refusal(identity) {
        return Ok(YieldAnswer::NotYieldable(match reason {
            NotYieldable::NoNotices => NotYieldable::NoSessionNotice,
            other => other,
        })
        .into());
    }
    let task_id = match &target {
        HeldReleaseTarget::Bash { task_id, .. } | HeldReleaseTarget::Watch(task_id) => task_id,
        HeldReleaseTarget::Unsupported => {
            return Ok(YieldAnswer::NotYieldable(NotYieldable::Tool).into())
        }
    };
    let mut registry = ctx.bash_background().clone();
    let mut metadata = registry.notice_metadata(task_id);
    if metadata.is_none() {
        // The ledger is shared by roots. A fresh route may resolve a different
        // actor than the one still supervising the original task.
        if let Some((owner, task)) = executor.actor_contexts().into_iter().find_map(|actor| {
            let registry = actor.bash_background().clone();
            registry
                .notice_metadata(task_id)
                .map(|task| (registry, task))
        }) {
            registry = owner;
            metadata = Some(task);
        }
    }
    let Some(metadata) =
        metadata.filter(|task| super::runner_notices::can_send_held_completion(identity, task))
    else {
        return Ok(YieldAnswer::NotYieldable(NotYieldable::NoSessionNotice).into());
    };
    match target {
        HeldReleaseTarget::Bash {
            task_id,
            watch_available,
        } => {
            let text = crate::commands::bash_orchestrate::format_wait_detach_message(
                &task_id,
                false,
                watch_available,
            );
            let frame = ledger::RecordedFrame {
                ty: FrameType::Response,
                body: json!({"content": [{"type":"text", "text":text}]})
                    .to_string()
                    .into_bytes(),
            };
            let _task_identity =
                crate::bash_background::task_identity_scope(metadata.launching_identity);
            let released = registry.release_held_bash(
                &task_id,
                &identity.session,
                &key,
                &scope,
                &frame,
                watch_available,
            )?;
            Ok(answer(released).into())
        }
        HeldReleaseTarget::Watch(_) => {
            if !metadata.notify_on_completion || metadata.completion_delivered {
                return Ok(YieldAnswer::NotYieldable(NotYieldable::NoSessionNotice).into());
            }
            let Some(signal) = metrics.watch_yields.held(&key) else {
                return Ok(YieldAnswer::NotYieldable(NotYieldable::NotWaiting).into());
            };
            let (tx, rx) = oneshot::channel();
            crate::commands::bash_watch::restart::request_watch_release(
                &signal,
                Box::new(move |wait, key, structured, response| {
                    let result = (|| -> Result<bool, String> {
                        let response =
                            crate::commands::bash_watch::restart::copy_watch_response(response);
                        let (frame, source) =
                            call_yield::recorded_watch(wait, structured, response)?;
                        let conn = db.lock().map_err(|e| e.to_string())?;
                        ledger::release_held(
                            &conn,
                            key,
                            &scope,
                            &target,
                            &frame,
                            source.as_deref(),
                            |_| Ok(()),
                        )
                        .map_err(|e| e.to_string())
                    })();
                    let result = result.map(answer).unwrap_or_else(unavailable);
                    let _ = tx.send(result);
                    result == YieldAnswer::Accepted
                }),
            );
            Ok(Release::Watch(rx))
        }
        HeldReleaseTarget::Unsupported => {
            unreachable!("only a task backed hold can reach this point")
        }
    }
}

fn answer(released: bool) -> YieldAnswer {
    if released {
        YieldAnswer::Accepted
    } else {
        YieldAnswer::UnknownCall
    }
}

fn unavailable(error: impl std::fmt::Display) -> YieldAnswer {
    log::warn!("held release did not commit: {error}");
    YieldAnswer::NotYieldable(NotYieldable::NotWaiting)
}
