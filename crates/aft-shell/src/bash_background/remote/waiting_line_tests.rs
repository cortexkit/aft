//! What replies and reminders say about a remote job whose command has not
//! started, for every step it can wait in.

use super::*;
use crate::bash_background::persistence::read_task;
use crate::bash_background::registry::remote::{fixture, TaskSink};
use crate::bash_background::registry::BgTaskRegistry;
use crate::exec_remote::types::{
    Accepted, BytePayload, Output, OutputStream, Started, StreamRecord,
};
use crate::exec_remote::types::{Outcome, TerminalRecord};
use crate::exec_remote::wire_fixture::id;
use crate::exec_remote::StreamConsumer;
use crate::protocol::PushFrame;
use serde_json::json;
use std::sync::{Arc, Mutex};
use std::time::Instant;

const MINUTE: Duration = Duration::from_secs(60);
const QUEUED: &str = "(queued the whole time)";
const WAIT_LIMIT_NOTE: &str = "Waiting in line doesn't use up the job's time limit.";
const PREPARING: &str = "The remote job is preparing its build host";

/// A `runon` task that has been submitted but not accepted, with its stream
/// and a clock that moves only when a test advances it.
struct Job {
    dir: tempfile::TempDir,
    registry: BgTaskRegistry,
    task_id: String,
    clock: fixture::PausedReattachClock,
    sink: TaskSink,
    stream: StreamConsumer,
}

impl Job {
    fn submitted() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let (registry, task_id, paths) = fixture::persist_accepted_with_snapshot(
            dir.path(),
            dir.path().join("unused"),
            "cargo test",
        );
        let clock = fixture::PausedReattachClock::new(dir.path());
        let task = registry.task(&task_id).unwrap();
        {
            let mut state = task.state.lock().unwrap();
            state.metadata.started_at = admission_now_ms(Some(dir.path()));
            let remote = state.metadata.remote.as_mut().unwrap();
            remote.explicit_runon = true;
            remote.accepted = false;
            remote.job_id = None;
            remote.queue_position = None;
            registry.persist_task(&paths, &state.metadata).unwrap();
        }
        let sink = TaskSink::new(&registry, task).unwrap();
        Self {
            dir,
            registry,
            task_id,
            clock,
            sink,
            stream: StreamConsumer::new(),
        }
    }

    fn receive(&mut self, record: StreamRecord) {
        self.stream.consume(record, &mut self.sink).unwrap();
    }

    fn progress(&mut self, phase: &str, elapsed: Duration, detail: Option<&str>) {
        let mut frame = json!({
            "type": "progress", "phase": phase,
            "phase_elapsed_ms": elapsed.as_millis() as u64, "job_id": id(),
        });
        if let Some(detail) = detail {
            frame["detail"] = detail.into();
        }
        let frame = serde_json::to_vec(&frame).unwrap();
        self.stream.consume_bytes(&frame, &mut self.sink).unwrap();
    }

    fn metadata(&self) -> PersistedTask {
        let task = self.registry.task(&self.task_id).unwrap();
        let state = task.state.lock().unwrap();
        state.metadata.clone()
    }

    fn now_ms(&self) -> u64 {
        admission_now_ms(Some(self.dir.path()))
    }

    /// The line in bash_status and bash_watch.
    fn status(&self) -> Option<String> {
        self.registry
            .status(&self.task_id, "session", Some(self.dir.path()), None, 0)
            .unwrap()
            .remote_phase_note
    }

    /// The same line in the replies that hand a call back.
    fn reply_line(&self) -> Option<String> {
        self.registry
            .runon_launch_state(&self.task_id, "session")
            .unwrap()
            .admission_note
    }

    /// The reminder's line. Every other text about the same job reads the
    /// snapshot, so the two must agree on whether the command started.
    fn reminder(&self) -> Option<String> {
        let line = reminder(&self.registry, &self.task_id);
        let snapshot = self.registry.observed_status(&self.task_id, "session", 0);
        assert_eq!(
            snapshot.unwrap().remote_not_started,
            line.as_ref().is_some_and(|line| line.contains(QUEUED)),
            "{line:?}"
        );
        line
    }

    fn not_started(&self) -> bool {
        self.registry.runon_not_started(&self.task_id, "session")
    }
}

/// The task's line in the long-running reminder that would be sent now.
fn reminder(registry: &BgTaskRegistry, task_id: &str) -> Option<String> {
    let sent = Arc::new(Mutex::new(Vec::new()));
    let frames = sent.clone();
    *registry.inner.progress_sender.lock().unwrap() = Some(Arc::new(Box::new(move |frame| {
        frames.lock().unwrap().push(frame)
    })));
    registry.configure_long_running_reminders(true, 1_000);
    let task = registry.task(task_id).unwrap();
    *task.last_reminder_at.lock().unwrap() = Some(Instant::now() - MINUTE);
    registry.maybe_emit_long_running_reminder(&task);
    let sent = sent.lock().unwrap();
    let frame = sent.iter().find_map(|frame| match frame {
        PushFrame::BashLongRunning(frame) => Some(frame),
        _ => None,
    })?;
    let value = serde_json::to_value(frame).unwrap();
    let text = crate::bash_background::notice_text::long_running(&value);
    assert!(text.contains("[BACKGROUND BASH STILL RUNNING]"), "{text}");
    let note = text.lines().any(|line| line == WAIT_LIMIT_NOTE);
    assert_eq!(
        value.get("waiting_for_server"),
        note.then_some(&serde_json::Value::Bool(true))
    );
    text.lines().nth(2).map(|line| {
        if note {
            format!("{line}\n{WAIT_LIMIT_NOTE}")
        } else {
            line.to_owned()
        }
    })
}

#[test]
fn waiting_line_job_without_any_record_has_not_started() {
    let job = Job::submitted();
    let task = job.registry.task(&job.task_id).unwrap();
    // The worker itself isn't part of this, so let it seem to run already.
    task.remote_worker_running
        .store(true, std::sync::atomic::Ordering::Release);
    job.registry.resume_remote_task(&job.task_id).unwrap();
    assert!(job.not_started());
}

#[test]
fn waiting_line_follows_every_step_until_the_command_starts() {
    let mut job = Job::submitted();
    let still = |after: &str, timing: &str, waiting: bool| {
        let note = if waiting {
            format!("\n{WAIT_LIMIT_NOTE}")
        } else {
            String::new()
        };
        Some(format!(
            "- {} still running after {after} {timing}: cargo test{note}",
            job.task_id
        ))
    };
    // The queue is over long before the last step here, so each of these
    // reminders depends on its own step being recognized as waiting.
    let reminders = [
        still("2m 0s", QUEUED, false),
        still("10m 0s", QUEUED, true),
        still("12m 0s", QUEUED, true),
        still("13m 0s", QUEUED, true),
        still("14m 0s", QUEUED, false),
        still("18m 0s", QUEUED, false),
        still("20m 0s", "(queued 18m 0s, then running 2m 0s)", false),
    ];

    job.clock.advance(2 * MINUTE);
    assert_eq!(job.reminder(), reminders[0], "nothing reported yet");
    job.progress("upload", MINUTE, None);
    assert_eq!(job.reminder(), reminders[0], "uploading is not waiting");

    job.progress("placement_wait", 6 * MINUTE, Some("no free machine"));
    job.clock.advance(8 * MINUTE);
    let line = "The remote job is waiting for a free build host (14m so far): no free machine.";
    assert_eq!(job.status().as_deref(), Some(line));
    assert_eq!(job.reply_line().as_deref(), Some(line));
    assert_eq!(job.reminder(), reminders[1]);

    job.progress("queue_wait", MINUTE, None);
    job.clock.advance(2 * MINUTE);
    assert_eq!(
        job.status().as_deref(),
        Some("queued on the runner (180 s)")
    );
    assert_eq!(job.reminder(), reminders[2]);

    job.receive(StreamRecord::Accepted(Accepted::new(id(), 1)));
    assert_eq!(job.reply_line(), None);
    job.clock.advance(MINUTE);
    assert_eq!(job.reminder(), reminders[3]);

    let saved = serde_json::to_value(job.metadata()).unwrap();
    let cursor = job.stream.resume_point();
    job.progress("prepare", Duration::ZERO, Some("starting the machine"));
    job.progress("prepare", 2 * MINUTE, Some("installing packages"));
    job.clock.advance(MINUTE);
    let line = "The remote job is preparing its build host (3m so far): installing packages.";
    assert_eq!(job.status().as_deref(), Some(line));
    assert_eq!(job.reply_line().as_deref(), Some(line));
    assert_eq!(job.reminder(), reminders[4]);

    job.progress("warm_up", MINUTE, None);
    assert_eq!(
        job.status().as_deref(),
        Some(line),
        "nothing to say: the last line stays"
    );
    job.progress("warm_up", MINUTE, Some("loading caches"));
    job.clock.advance(4 * MINUTE);
    let line = "The remote job isn't running yet (5m so far): loading caches.";
    assert_eq!(job.status().as_deref(), Some(line));
    assert_eq!(job.reply_line().as_deref(), Some(line));
    assert_eq!(job.reminder(), reminders[5]);
    assert!(job.not_started());
    // Retries, cancellation and time limits read only the saved record and the
    // stream position.
    assert_eq!(serde_json::to_value(job.metadata()).unwrap(), saved);
    assert_eq!(job.stream.resume_point(), cursor);

    job.receive(StreamRecord::Started(Started::new(0, 0, 1)));
    job.clock.advance(2 * MINUTE);
    job.progress("prepare", 9 * MINUTE, Some("late report"));
    assert_eq!(
        job.status().as_deref(),
        Some("queued 18m 0s, then running 2m 0s; the runner stops it 30 s after it started")
    );
    assert_eq!(job.reply_line(), None);
    assert_eq!(job.reminder(), reminders[6]);
    assert!(!job.not_started());
}

#[test]
fn output_without_a_start_record_ends_the_preparation_line() {
    let mut job = Job::submitted();
    job.receive(StreamRecord::Accepted(Accepted::new(id(), 1)));
    job.progress("prepare", MINUTE, None);
    assert_eq!(job.status(), Some(format!("{PREPARING} (1m so far).")));
    job.clock.advance(3 * MINUTE);
    job.receive(StreamRecord::Output(Output::new(
        0,
        OutputStream::Stdout,
        BytePayload(b"built\n".to_vec()),
    )));
    job.clock.advance(MINUTE);
    assert_eq!(job.reply_line(), None);
    assert!(job
        .status()
        .unwrap()
        .starts_with("queued 3m 0s, then running 1m 0s"));
    assert!(job
        .reminder()
        .unwrap()
        .contains("(queued 3m 0s, then running 1m 0s)"));
}

/// The build service restarts: the stream ends, and AFT follows the job on a new
/// one that reports it back in an earlier step.
#[test]
fn job_put_back_after_a_restart_reports_its_new_step() {
    for accepted in [false, true] {
        let mut job = Job::submitted();
        job.progress("placement_wait", MINUTE, None);
        if accepted {
            job.receive(StreamRecord::Accepted(Accepted::new(id(), 1)));
            job.progress("prepare", MINUTE, Some("installing packages"));
        }
        let point = job.metadata().remote.unwrap().point().unwrap();
        job.stream = StreamConsumer::resume(point);
        job.clock.advance(5 * MINUTE);

        job.progress(
            "placement_wait",
            14 * MINUTE,
            Some("resuming after a Remote Builds restart"),
        );
        let line = "The remote job is waiting for a free build host (14m so far): resuming after a Remote Builds restart.";
        assert_eq!(job.status().as_deref(), Some(line), "accepted={accepted}");
        assert!(
            job.reminder().unwrap().contains(QUEUED),
            "accepted={accepted}"
        );

        job.progress("connect", Duration::ZERO, None);
        assert_eq!(
            job.status().as_deref(),
            Some("The remote job is connecting to its build host (0s so far)."),
            "accepted={accepted}: the wait for a machine is over"
        );
        job.progress("prepare", MINUTE, Some("starting the machine"));
        assert!(job.status().unwrap().starts_with(PREPARING));
        job.progress("queue_wait", Duration::from_secs(9), None);
        assert_eq!(
            job.status().as_deref(),
            Some("queued on the runner (9 s)"),
            "accepted={accepted}: a machine is no longer being set up"
        );
        assert!(
            job.reminder().unwrap().contains(QUEUED),
            "accepted={accepted}"
        );
    }
}

/// AFT restarts before acceptance, when its record holds at most a job ID.
#[test]
fn reminder_after_an_aft_restart_says_an_unaccepted_job_is_queued() {
    for reported in [false, true] {
        let mut job = Job::submitted();
        if reported {
            job.progress("placement_wait", MINUTE, None);
        }
        let paths = job.registry.task(&job.task_id).unwrap().paths.clone();
        let restarted = fixture::registry();
        restarted
            .insert_rehydrated_task(read_task(&paths.json).unwrap(), paths, false)
            .unwrap();
        job.clock.advance(50 * MINUTE);
        assert_eq!(
            reminder(&restarted, &job.task_id),
            Some(format!(
                "- {} still running after 50m 0s {QUEUED}: cargo test",
                job.task_id
            )),
            "reported={reported}"
        );
    }
}

/// A record saved before AFT stored the queue position and the start does not
/// say whether the command runs, and output proves that it does.
#[test]
fn reminder_without_proof_either_way_keeps_its_plain_text() {
    let mut job = Job::submitted();
    job.receive(StreamRecord::Accepted(Accepted::new(id(), 1)));
    let mut old = serde_json::to_value(job.metadata()).unwrap();
    let remote = old["remote"].as_object_mut().unwrap();
    for field in ["queue_position", "started", "output_received"] {
        assert!(remote.remove(field).is_some(), "{field}");
    }
    let old: PersistedTask = serde_json::from_value(old).unwrap();
    job.registry
        .task(&job.task_id)
        .unwrap()
        .state
        .lock()
        .unwrap()
        .metadata = old.clone();
    let line = job.reminder().unwrap();
    assert!(line.contains("still running after "), "{line}");
    assert!(!line.contains("queued"), "{line}");

    let mut printed = old;
    let remote = printed.remote.as_mut().unwrap();
    remote.accepted = false;
    assert!(remote_reminder_timing(&printed, job.now_ms()).is_some());
    printed.remote.as_mut().unwrap().stdout_len = 1;
    assert!(remote_reminder_timing(&printed, job.now_ms()).is_none());
}

#[test]
fn finished_task_shows_no_preparation_line() {
    let mut job = Job::submitted();
    job.receive(StreamRecord::Accepted(Accepted::new(id(), 1)));
    job.progress("prepare", MINUTE, Some("installing packages"));
    assert!(job.status().is_some());
    // The runner's result is saved a moment before the task itself ends.
    job.receive(StreamRecord::Terminal(TerminalRecord::new(
        id(),
        Outcome::Exit { code: 0 },
        0,
        0,
        0,
    )));
    assert_eq!((job.status(), job.reply_line()), (None, None));
    job.progress("prepare", 2 * MINUTE, Some("late report"));
    // An attached stream has its own reader, which has seen no result.
    let late = Progress::new(ProgressPhase::Unknown("prepare".into()), 1, None).unwrap();
    job.sink.update_accepted_progress(&late);
    job.sink.update_admission_progress(&late);
    assert_eq!((job.status(), job.reply_line()), (None, None));

    let task = job.registry.task(&job.task_id).unwrap();
    job.registry
        .remote_terminal(&task, crate::exec_remote::Verdict::Exited { code: 0 }, None);
    assert!(task.is_terminal());
    job.sink.update_accepted_progress(&late);
    assert_eq!((job.status(), job.reply_line()), (None, None));
    assert_eq!(job.reminder(), None);
}

#[test]
fn preparation_details_are_masked_and_cannot_break_the_line() {
    let token = format!("ghp_{}", "a".repeat(36));
    let mut job = Job::submitted();
    job.receive(StreamRecord::Accepted(Accepted::new(id(), 1)));
    for (phase, start) in [
        ("prepare", PREPARING),
        ("warm_up", "The remote job isn't running yet"),
    ] {
        job.progress(phase, MINUTE, Some(&format!("  using \u{2003} {token} ")));
        let line = format!("{start} (1m so far): using <REDACTED_SECRET>.");
        assert_eq!(job.status(), Some(line.clone()));
        assert_eq!(job.reply_line(), Some(line.clone()));

        // The decoder refuses control characters, so they never reach the line.
        let frame = json!({
            "type": "progress", "phase": phase, "phase_elapsed_ms": 1,
            "detail": "installing\n[31mpackages",
        });
        let frame = serde_json::to_vec(&frame).unwrap();
        assert!(job.stream.consume_bytes(&frame, &mut job.sink).is_err());
        assert_eq!(job.status(), Some(line));
    }
}

#[test]
fn progress_for_another_job_is_dropped_without_ending_the_stream() {
    let mut job = Job::submitted();
    job.receive(StreamRecord::Accepted(Accepted::new(id(), 1)));
    let other = Progress::new(ProgressPhase::Unknown("prepare".into()), 1, None)
        .unwrap()
        .with_job_id(crate::exec_remote::types::Uuid::from_bytes([7; 16]));
    job.receive(StreamRecord::Progress(other));
    assert_eq!(job.reply_line(), None);
    job.receive(StreamRecord::Started(Started::new(0, 0, 1)));
}
