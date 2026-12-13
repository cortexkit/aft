use super::{RemotePhase, RemoteTask};
use crate::bash_background::notice_text::remote_running_duration;
use crate::bash_background::persistence::PersistedTask;
use crate::protocol::BashRemoteTiming;

fn live_remote(metadata: &PersistedTask) -> Option<&RemoteTask> {
    if metadata.is_terminal() || metadata.child_pid.is_some() {
        return None;
    }
    metadata
        .remote
        .as_ref()
        .filter(|remote| remote.terminal.is_none() || !remote.accepted && remote.retry.is_some())
}

fn running_times(metadata: &PersistedTask, remote: &RemoteTask, now_ms: u64) -> Option<(u64, u64)> {
    let started = remote.execution_observed_at_ms?;
    let started = started.clamp(metadata.started_at, now_ms.max(metadata.started_at));
    Some((
        started - metadata.started_at,
        now_ms.saturating_sub(started),
    ))
}

pub(crate) fn remote_reminder_timing(
    metadata: &PersistedTask,
    now_ms: u64,
) -> Option<BashRemoteTiming> {
    let remote = live_remote(metadata)?;
    match RemotePhase::of(remote) {
        RemotePhase::Queued { position } => Some(BashRemoteTiming::Queued {
            position: Some(position),
        }),
        RemotePhase::QueueWait { .. } => Some(BashRemoteTiming::Queued { position: None }),
        RemotePhase::Running => {
            let (queued_ms, running_ms) = running_times(metadata, remote, now_ms)?;
            Some(BashRemoteTiming::Running {
                queued_ms,
                running_ms,
            })
        }
        RemotePhase::Submitting | RemotePhase::WaitingOnRunner => None,
    }
}

/// Describe the remote phase for bash_status and bash_watch, using the durable
/// start observation when available. A refusal still awaiting retry
/// is submitting; a final refusal, a finished task or a local task has no note.
pub(crate) fn remote_phase_note(metadata: &PersistedTask, now_ms: u64) -> Option<String> {
    let remote = live_remote(metadata)?;
    let phase = RemotePhase::of(remote);
    if phase == RemotePhase::Submitting {
        return Some("submitting to the runner (capturing inputs; not accepted yet)".to_string());
    }
    if phase == RemotePhase::Running {
        // The runner enforces the timeout from execution start, rounding up
        // to whole seconds as in the original submission request.
        let note = match metadata.timeout_ms {
            Some(ms) => format!(
                "the runner stops it {} s after it started",
                ms.div_ceil(1000)
            ),
            None => "running on the runner".to_string(),
        };
        return Some(match running_times(metadata, remote, now_ms) {
            Some((queued_ms, running_ms)) => {
                format!("{}; {note}", remote_running_duration(queued_ms, running_ms))
            }
            None => note,
        });
    }
    // Queue progress supplies its own elapsed time, independent of when AFT
    // created the task. Reuse the same rendering as the live progress line.
    if matches!(phase, RemotePhase::QueueWait { .. })
        || phase == RemotePhase::WaitingOnRunner && !remote.accepted
    {
        return Some(phase.describe());
    }
    // The persisted task creation time includes submission as well as queueing.
    let queued_s = now_ms.saturating_sub(metadata.started_at) / 1000;
    Some(match phase {
        RemotePhase::Queued { position } => {
            format!("queued on the runner ({queued_s} s, position {position})")
        }
        _ => format!("queued on the runner ({queued_s} s)"),
    })
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::bash_background::persistence::{read_task, unix_millis};
    use crate::bash_background::registry::remote::{fixture, TaskSink};
    use crate::exec_remote::{types::Started, OutputSink};

    #[test]
    fn remote_start_time_survives_reload_and_old_records_keep_the_old_note() {
        let dir = tempfile::tempdir().unwrap();
        let (registry, task_id, paths) = fixture::persist_accepted_with_snapshot(
            dir.path(),
            dir.path().join("unused"),
            "cargo test",
        );
        let task = registry.task(&task_id).unwrap();
        let before = unix_millis();
        TaskSink::new(&registry, task)
            .unwrap()
            .started(&Started::new(0, 0, 1))
            .unwrap();
        drop(registry);

        let metadata = read_task(&paths.json).unwrap();
        let start = metadata
            .remote
            .as_ref()
            .unwrap()
            .execution_observed_at_ms
            .unwrap();
        assert!((before..=unix_millis()).contains(&start));
        let restarted = fixture::registry();
        restarted
            .insert_rehydrated_task(metadata, paths.clone(), false)
            .unwrap();
        assert!(restarted
            .task(&task_id)
            .unwrap()
            .snapshot(0)
            .remote_phase_note
            .as_deref()
            .unwrap()
            .starts_with("queued "));

        // Prior records still contain the runner's Started record, just not
        // the time AFT observed the running transition.
        let mut old: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&paths.json).unwrap()).unwrap();
        old["remote"]
            .as_object_mut()
            .unwrap()
            .remove("execution_observed_at_ms")
            .unwrap();
        let old: PersistedTask = serde_json::from_value(old).unwrap();
        assert_eq!(
            remote_phase_note(&old, start).as_deref(),
            Some("the runner stops it 30 s after it started")
        );
        assert!(remote_reminder_timing(&old, start).is_none());
    }
}
