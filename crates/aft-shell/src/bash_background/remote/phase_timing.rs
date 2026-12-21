use super::RemoteTask;
use crate::bash_background::notice_text::remote_running_duration;
use crate::bash_background::persistence::{unix_millis, PersistedTask};
#[cfg(unix)]
use crate::exec_remote::types::Progress;
use crate::exec_remote::types::ProgressPhase;
#[cfg(unix)]
use crate::lsp::manager::format_retry_delay;
use crate::protocol::BashRemoteTiming;
#[cfg(not(unix))]
use aft_inspect::lsp::manager::format_retry_delay;
use std::path::Path;
use std::time::Duration;

/// Where a remote job is, as far as its own stream has shown.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RemotePhase {
    /// Inputs are still being submitted; the runner has not accepted the job.
    Submitting,
    /// Submitted, but the runner has not supplied queue or execution evidence.
    WaitingOnRunner,
    /// Accepted at this queue position, and nothing has shown it started.
    Queued { position: u32 },
    /// The runner reported queue waiting without a queue position.
    QueueWait {
        elapsed_ms: u64,
        received_at_ms: Option<u64>,
    },
    /// The command has started on the runner.
    Running,
}

impl RemotePhase {
    /// New runners report `Started`; output also proves execution for older runners.
    pub fn of(remote: &RemoteTask) -> Self {
        if !remote.accepted && remote.terminal.is_some() {
            Self::Submitting
        } else if remote.started.is_some() || remote.output_received {
            Self::Running
        } else if let (Some(_), Some(position)) = (remote.job_id, remote.queue_position) {
            Self::Queued { position }
        } else if let Some(elapsed_ms) = remote.queue_wait_ms {
            Self::QueueWait {
                elapsed_ms,
                received_at_ms: remote.queue_wait_received_at_ms,
            }
        } else if !remote.accepted && remote.job_id.is_none() {
            Self::Submitting
        } else {
            Self::WaitingOnRunner
        }
    }

    /// A stable machine-readable name for replies.
    pub fn tag(self) -> &'static str {
        match self {
            Self::Submitting => "submitting",
            Self::WaitingOnRunner => "waiting_on_runner",
            Self::Queued { .. } | Self::QueueWait { .. } => "queued",
            Self::Running => "running",
        }
    }

    /// The phase in words, naming the runner.
    pub fn describe(self) -> String {
        self.describe_at(unix_millis())
    }

    fn describe_at(self, now_ms: u64) -> String {
        match self {
            Self::Submitting => "submitting to ck-motor (capturing inputs; not accepted yet)".to_string(),
            Self::WaitingOnRunner => {
                "waiting on the runner (ck-motor has not reported a queue position or any output yet)"
                    .to_string()
            }
            Self::Queued { .. } => "queued on ck-motor (no output yet)".to_string(),
            Self::QueueWait {
                elapsed_ms,
                received_at_ms,
            } => {
                let elapsed_ms = received_at_ms.map_or(elapsed_ms, |received| {
                    elapsed_at(elapsed_ms, received, now_ms)
                });
                format!("queued on the runner ({} s)", elapsed_ms / 1000)
            }
            Self::Running => "running on ck-motor (execution started)".to_string(),
        }
    }
}

fn elapsed_at(elapsed_ms: u64, received_at_ms: u64, now_ms: u64) -> u64 {
    elapsed_ms.saturating_add(now_ms.saturating_sub(received_at_ms))
}

pub(crate) fn admission_now_ms(_root: Option<&Path>) -> u64 {
    #[cfg(all(unix, any(test, feature = "test-support")))]
    return super::source_cancel::runner_wall_now_ms(_root);
    #[cfg(not(all(unix, any(test, feature = "test-support"))))]
    unix_millis()
}

#[derive(Clone, Debug)]
pub(crate) struct RemoteAdmissionProgress {
    phase: ProgressPhase,
    elapsed_ms: u64,
    received_at_ms: u64,
    detail: String,
}

impl RemoteAdmissionProgress {
    #[cfg(unix)]
    pub(super) fn from_frame(progress: &Progress, received_at_ms: u64) -> Option<Self> {
        let phase = progress.phase();
        if !matches!(
            phase,
            ProgressPhase::QueueWait
                | ProgressPhase::Upload
                | ProgressPhase::PlacementWait
                | ProgressPhase::Connect
        ) {
            return None;
        }
        let detail = progress
            .detail()
            .filter(|_| !matches!(phase, ProgressPhase::QueueWait))
            .map(super::admission::admission_progress_detail)
            .unwrap_or_default();
        Some(Self {
            phase: phase.clone(),
            elapsed_ms: progress.phase_elapsed_ms(),
            received_at_ms,
            detail,
        })
    }

    pub(crate) fn render(&self, now_ms: u64) -> String {
        let step = match self.phase {
            ProgressPhase::QueueWait => {
                return RemotePhase::QueueWait {
                    elapsed_ms: self.elapsed_ms,
                    received_at_ms: Some(self.received_at_ms),
                }
                .describe_at(now_ms);
            }
            ProgressPhase::Upload => "uploading its files",
            ProgressPhase::PlacementWait => "waiting for a free build host",
            ProgressPhase::Connect => "connecting to its build host",
            _ => unreachable!("only admission phases have a progress note"),
        };
        let elapsed_ms = elapsed_at(self.elapsed_ms, self.received_at_ms, now_ms);
        let elapsed = format_retry_delay(Duration::from_millis(elapsed_ms));
        if self.detail.is_empty() {
            format!("The remote job is {step} ({elapsed} so far).")
        } else {
            format!(
                "The remote job is {step} ({elapsed} so far): {}.",
                self.detail
            )
        }
    }
}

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
        return Some(phase.describe_at(now_ms));
    }
    // The persisted task creation time includes submission as well as queueing.
    let queued_s = now_ms.saturating_sub(metadata.started_at) / 1000;
    Some(format!("queued on the runner ({queued_s} s)"))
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
