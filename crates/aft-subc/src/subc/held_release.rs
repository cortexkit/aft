//! The durable half of `tool.yield` for a call that already sent a held reply.

use super::call_yield::{self, NotYieldable, YieldAnswer, YieldReason};
use super::{DispatchPathMetrics, RouteIdentity};
use crate::context::Executor;
use crate::db::call_ledger::{self as ledger, HeldReleaseTarget};
use std::sync::Arc;
use tokio::sync::oneshot;

pub(super) async fn try_release(
    executor: Arc<Executor>,
    identity: RouteIdentity,
    metrics: Arc<DispatchPathMetrics>,
    key: ledger::Key,
    reason: YieldReason,
) -> YieldAnswer {
    match tokio::task::spawn_blocking(move || begin(&executor, &identity, &metrics, key, reason))
        .await
    {
        Ok(Ok(Release::Answer(answer))) => answer,
        Ok(Ok(Release::Watch(rx))) => rx
            .await
            .unwrap_or(YieldAnswer::NotYieldable(NotYieldable::NotWaiting)),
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
    reason: YieldReason,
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
    if !reason.is_handoff() {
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
    if let Some(refusal) = reason.setting_refusal(&identity.clone().for_request(executor)) {
        return Ok(YieldAnswer::NotYieldable(refusal).into());
    }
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
            ref task_id,
            watch_available,
            include_structured,
        } => {
            let handoff = metrics
                .held_bash_calls
                .restart_hold(task_id)
                .unwrap_or_else(|| {
                    restarted_target(&registry, task_id, identity, &key, watch_available)
                });
            let result = super::bash::background_handoff_result(
                &handoff,
                super::bash::person_detach_message(&handoff),
            );
            let (frame, source) = call_yield::recorded_held_result(&result, include_structured)?;
            let _task_identity =
                crate::bash_background::task_identity_scope(Some(identity.task_identity()));
            let released = registry.release_held_bash(
                &identity.session,
                &key,
                &scope,
                &target,
                &frame,
                source.as_deref(),
            )?;
            if released {
                metrics.held_bash_calls.forget_restart_hold(task_id);
            }
            Ok(answer(released).into())
        }
        HeldReleaseTarget::Watch(_) => {
            if !metadata.notify_on_completion || metadata.completion_delivered {
                return Ok(YieldAnswer::NotYieldable(NotYieldable::NoSessionNotice).into());
            }
            let signal = match held_watch_signal(&metrics.watch_yields, &key) {
                Ok(signal) => signal,
                Err(answer) => return Ok(answer.into()),
            };
            let (tx, rx) = oneshot::channel();
            let requested = crate::commands::bash_watch::restart::request_watch_release(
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
            if requested {
                Ok(Release::Watch(rx))
            } else {
                Ok(YieldAnswer::NotYieldable(NotYieldable::NotWaiting).into())
            }
        }
        HeldReleaseTarget::Unsupported => {
            unreachable!("only a task backed hold can reach this point")
        }
    }
}

/// The detach target of a held call whose live one is gone: AFT restarted
/// after the hold, so the call's own format context and request ID were lost.
/// The reply keeps the same wording, deadline note and structured fields.
fn restarted_target(
    registry: &crate::bash_background::BgTaskRegistry,
    task_id: &str,
    identity: &RouteIdentity,
    key: &ledger::Key,
    watch_available: bool,
) -> super::drain::BashDetachTarget {
    super::drain::BashDetachTarget {
        run_scoped: false,
        task_id: task_id.to_owned(),
        session_id: identity.session.clone(),
        wait_mode: false,
        worker_session: false,
        server_completion: false,
        late_results: true,
        registry: registry.clone(),
        reply_cache: registry.drain_reply_cache(task_id, &identity.session),
        request_id: key.call_key.clone(),
        ver: subc_protocol::PROTOCOL_VERSION,
        flags: super::control_flags(),
        format_context: crate::subc_format::FormatContext {
            bash_watch_available: Some(watch_available),
            bash_hint_names: crate::bash_background::BashHintNames::for_harness_label(
                &identity.harness,
            ),
            ..Default::default()
        },
    }
}
pub(super) fn held_watch_signal(
    watches: &call_yield::WatchYields,
    key: &ledger::Key,
) -> Result<Arc<crate::commands::bash_watch::YieldSignal>, YieldAnswer> {
    watches
        .held(key)
        .ok_or(YieldAnswer::NotYieldable(NotYieldable::NotWaiting))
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::subc::{test_support, BindTrust};

    #[test]
    fn restarted_held_bash_release_reply_uses_the_releasing_harness() {
        let (_dir, root) = test_support::test_root("restarted-held-bash-release");
        let registry = crate::bash_background::BgTaskRegistry::default();
        let key = ledger::Key {
            carrier: "reserved:thalamus-harness".into(),
            call_key: "held-bash".into(),
        };
        for (harness, task_arg) in [
            ("pi", "taskId"),
            ("opencode", "taskId"),
            ("runner", "taskId"),
        ] {
            let identity = test_support::route_identity_with_harness(
                &root,
                "session",
                BindTrust::FirstParty,
                harness,
            );
            let target = restarted_target(&registry, "bash-1", &identity, &key, false);
            let result = super::super::bash::background_handoff_result(
                &target,
                super::super::bash::person_detach_message(&target),
            );
            let (frame, _) = call_yield::recorded_held_result(&result, false).unwrap();
            let body: serde_json::Value = serde_json::from_slice(&frame.body).unwrap();
            let text = body["content"][0]["text"].as_str().unwrap();
            assert!(
                text.contains(&format!(
                    "use bash_status({{ {task_arg}: \"bash-1\" }}) to inspect output or bash_kill({{ {task_arg}: \"bash-1\" }}) to terminate."
                )),
                "{harness}: {text}"
            );
        }
    }
}
