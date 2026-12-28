//! When a waiting `bash_watch` with a pattern reads the captures, and that
//! skipping the read never delays a match or the news of the task's end. The
//! tests count looks, not time: the park hook runs between two looks.

use super::poll_tests::{on_park, scans, HookGuard};
use super::*;
use crate::bash_background::persistence::{
    create_task_layout, replace_artifact_with_tail, write_task_at, PersistedTask, TaskPaths,
};
use crate::bash_background::{BashShell, HardKill, TaskSlot};
use crate::sandbox_spawn::SpawnPlan;
use aft_engine::test_bridge::bash_remote::remote_support::accepted_task_past_runner_timeout_for_test;
use std::io::Write as _;

const SESSION: &str = "watch-scan";
/// How long a test waits for a process or a thread. Generous: only a broken
/// test reaches it.
const PATIENCE: Duration = Duration::from_secs(120);
/// The look after which a test makes something happen.
const QUIET_LOOKS: usize = 5;

/// A running task and what a watch of it needs.
pub(super) struct Subject {
    registry: BgTaskRegistry,
    task_id: String,
    dir: tempfile::TempDir,
    _remote_dir: Option<tempfile::TempDir>,
}

impl Subject {
    pub(super) fn local(command: &str, hard_kill: HardKill) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let registry = BgTaskRegistry::default();
        let task_id = registry
            .spawn_with_shell_in_slot(
                SpawnPlan::Unsandboxed,
                command,
                BashShell::Bash,
                "/bin/bash".into(),
                SESSION.into(),
                dir.path().into(),
                Default::default(),
                hard_kill,
                None,
                dir.path().into(),
                TaskSlot::Background { max: 1 },
                true,
                false,
                Some(dir.path().into()),
            )
            .unwrap();
        Self {
            registry,
            task_id,
            dir,
            _remote_dir: None,
        }
    }

    pub(super) fn pty(command: &str) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let registry = BgTaskRegistry::default();
        let task_id = registry
            .spawn_pty(
                SpawnPlan::Unsandboxed,
                command,
                SESSION.into(),
                dir.path().into(),
                Default::default(),
                HardKill::Default,
                None,
                dir.path().into(),
                1,
                true,
                false,
                Some(dir.path().into()),
                24,
                80,
            )
            .unwrap();
        Self {
            registry,
            task_id,
            dir,
            _remote_dir: None,
        }
    }

    pub(super) fn remote() -> Self {
        let registry = BgTaskRegistry::default();
        let (remote_dir, task) = accepted_task_past_runner_timeout_for_test(&registry, SESSION);
        Self {
            registry,
            task_id: task.task_id().to_owned(),
            dir: tempfile::tempdir().unwrap(),
            _remote_dir: Some(remote_dir),
        }
    }

    pub(super) fn paths(&self) -> TaskPaths {
        let task = self.registry.test_task(&self.task_id).unwrap();
        task.paths().clone()
    }

    pub(super) fn job(&self, pattern: Option<&str>) -> WatchJob {
        watch_job(&self.registry, &self.task_id, self.dir.path(), pattern)
    }

    /// Waits until the command's own output is there, so nothing but the test
    /// writes to a capture from then on.
    fn ready(self) -> Self {
        let paths = self.paths();
        let until = Instant::now() + PATIENCE;
        loop {
            let printed = [&paths.stdout, &paths.pty]
                .into_iter()
                .filter_map(|path| std::fs::read_to_string(path).ok())
                .any(|text| text.ends_with('\n'));
            if printed {
                return self;
            }
            assert!(Instant::now() < until, "the command never printed");
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}

impl Drop for Subject {
    fn drop(&mut self) {
        let _ = self.registry.kill(&self.task_id, SESSION);
    }
}

fn watch_job(
    registry: &BgTaskRegistry,
    task_id: &str,
    storage: &std::path::Path,
    pattern: Option<&str>,
) -> WatchJob {
    let now = Instant::now();
    WatchJob {
        registry: registry.clone(),
        task_id: task_id.into(),
        session: SESSION.into(),
        pattern: pattern.map(|text| {
            WaitPattern::Substring(regex::bytes::Regex::new(text).unwrap(), text.len())
        }),
        limit_ms: MAX_WATCH_TIMEOUT_MS,
        worker: true,
        hints: crate::bash_background::BashHintNames::CATALOG,
        worker_limit_ms: MAX_WATCH_TIMEOUT_MS,
        primary_cap_ms: 120_000,
        budget: ReplyBudget::with_deadline(now, now + PATIENCE),
        observation_only: false,
        storage_dir: storage.into(),
        project_root: None,
        yield_signal: None,
    }
}

fn append(path: &std::path::Path, bytes: &[u8]) {
    std::fs::OpenOptions::new()
        .append(true)
        .open(path)
        .unwrap()
        .write_all(bytes)
        .unwrap();
}

#[test]
fn agent_output_watch_matches_raw_but_only_echoes_the_literal_pattern() {
    let subject = Subject::local("printf 'ghp_%048d\\n' 0; sleep 60", HardKill::Default).ready();
    let key = format!("ghp_{:048}", 0);
    let mut watch = subject.job(None);
    watch.pattern = Some(WaitPattern::Regex(
        regex::bytes::Regex::new(r"ghp_[0-9]+").unwrap(),
    ));
    let cancellation = crate::executor::JobCancellation::new();
    let waited = watch.wait(&cancellation).unwrap();
    let reply = watch.reply(
        "watch",
        watch.observed_status(PREVIEW_BYTES).unwrap(),
        &waited,
    );
    assert_eq!(reply.data["waited"]["match"], "<REDACTED_SECRET>");
    assert!(!reply.data.to_string().contains(&key));

    let watch = subject.job(Some("ghp_0000"));
    let waited = watch.wait(&cancellation).unwrap();
    let reply = watch.reply(
        "literal",
        watch.observed_status(PREVIEW_BYTES).unwrap(),
        &waited,
    );
    assert_eq!(reply.data["waited"]["match"], "ghp_0000");
    assert!(!reply.data.to_string().contains(&key));

    append(&subject.paths().stdout, b"cfat_XXXXXXXXXX");
    let mut watch = subject.job(None);
    watch.pattern = Some(WaitPattern::Regex(
        regex::bytes::Regex::new(r"cfat_X+").unwrap(),
    ));
    let waited = watch.wait(&cancellation).unwrap();
    let reply = watch.reply(
        "in-flight",
        watch.observed_status(PREVIEW_BYTES).unwrap(),
        &waited,
    );
    assert_eq!(reply.data["waited"]["match"], "<REDACTED_SECRET>");
    assert!(!reply.data.to_string().contains("cfat_XXXXXXXXXX"));
}

#[test]
fn agent_watch_masks_a_key_and_keeps_plain_matches_in_a_long_line() {
    let subject = Subject::local("printf 'ready\\n'; sleep 60", HardKill::Default).ready();
    let key = format!("ghp_{:048}", 0);
    let path = subject.paths().stdout;
    let first = format!(
        "{} {key} first {}\n",
        ".".repeat(120),
        ".".repeat(20 * 1024)
    );
    append(&path, first.as_bytes());
    // Put the raw page boundary at a space inside a JSON credential; the
    // page reader does not move a boundary between separate words.
    let page_bytes = crate::bash_background::registry::ARTIFACT_PAGE_BYTES;
    let prefix = format!("{} {{\"password\":\"synthetic-key", ".".repeat(4000));
    let filled = std::fs::metadata(&path).unwrap().len() as usize;
    let gap = page_bytes - filled - prefix.len();
    let filler: Vec<u8> = (0..gap)
        .map(|i| {
            if i % 16 == 15 || i == gap - 1 {
                b'\n'
            } else {
                b'.'
            }
        })
        .collect();
    append(&path, &filler);
    let second = format!(
        "{prefix} across-page\"}} second {}\n",
        ".".repeat(16 * 1024)
    );
    append(&path, second.as_bytes());
    let first_page = subject
        .registry
        .read_artifact_page(&subject.task_id, SESSION, TaskArtifact::Stdout, 0)
        .unwrap();
    assert!(first_page.bytes.ends_with(b"\"password\":\"synthetic-key"));
    for (pattern, expected) in [
        (r"ghp_[0-9]+ first", "<REDACTED_SECRET> first"),
        (
            r"synthetic-key across-page",
            "\"password\":\"<REDACTED_SECRET>\"",
        ),
        ("second", "second"),
    ] {
        let mut watch = subject.job(None);
        watch.pattern = Some(WaitPattern::Regex(
            regex::bytes::Regex::new(pattern).unwrap(),
        ));
        let waited = watch
            .wait(&crate::executor::JobCancellation::new())
            .unwrap();
        let reply = watch.reply(
            "long",
            watch.observed_status(PREVIEW_BYTES).unwrap(),
            &waited,
        );
        assert_eq!(reply.data["waited"]["match"], expected);
        assert!(!reply.data.to_string().contains(&key));
        assert!(!reply.data.to_string().contains("synthetic-key across-page"));
    }
}

/// Runs `event` after a few looks that found nothing. The very next look has
/// to end the wait: looking a second time after the event fails the test.
fn after_quiet_looks(event: impl FnOnce() + 'static) -> HookGuard {
    let (mut event, mut looks) = (Some(event), 0);
    on_park(move |_, _| {
        looks += 1;
        if looks == QUIET_LOOKS {
            event.take().unwrap()();
        }
        assert!(looks <= QUIET_LOOKS, "the look after the event missed it");
        true
    })
}

fn wait_for_end(registry: &BgTaskRegistry, task_id: &str) {
    let until = Instant::now() + PATIENCE;
    while !registry
        .observed_status(task_id, SESSION, 0)
        .unwrap()
        .info
        .status
        .is_terminal()
    {
        assert!(Instant::now() < until, "the task never ended");
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// How often a wait for a pattern that never comes reads the captures in
/// `looks` looks.
fn scans_in(subject: &Subject, looks: usize) -> usize {
    let signal = Arc::new(YieldSignal::default());
    let mut job = subject.job(Some("NEVER"));
    job.yield_signal = Some(signal.clone());
    let mut seen = 1;
    let _hook = on_park(move |_, _| {
        seen += 1;
        if seen == looks {
            // The flag alone ends the wait. `request` would also wake the
            // waiter, whose lock this thread holds here.
            signal.requested.store(true, Ordering::SeqCst);
        }
        true
    });
    let before = scans();
    let waited = job.wait(&crate::executor::JobCancellation::new()).unwrap();
    assert_eq!(waited.reason, WaitReason::Timeout);
    scans() - before
}

#[test]
fn bash_watch_reads_the_captures_once_while_nothing_is_written() {
    for (kind, subject) in [
        (
            "local",
            Subject::local("echo ready; sleep 300", HardKill::Default).ready(),
        ),
        ("pty", Subject::pty("echo ready; sleep 300").ready()),
        ("remote", Subject::remote()),
    ] {
        assert_eq!(scans_in(&subject, 50), 1, "{kind}");
    }
}

#[test]
fn bash_watch_finds_output_written_after_quiet_looks_on_the_next_look() {
    for (artifact, stream) in [("stdout", "stdout"), ("stderr", "stderr")] {
        let subject = Subject::local("echo ready; sleep 300", HardKill::Default).ready();
        let paths = subject.paths();
        let path = if artifact == "stdout" {
            paths.stdout
        } else {
            paths.stderr
        };
        let offset = std::fs::metadata(&path).unwrap().len();
        let _hook = after_quiet_looks(move || append(&path, b"FINAL-MATCH\n"));
        let waited = subject
            .job(Some("FINAL-MATCH"))
            .wait(&crate::executor::JobCancellation::new())
            .unwrap();
        assert_eq!(
            waited.matched,
            Some(("FINAL-MATCH".into(), offset, Some(stream)))
        );
    }
}

/// The front of a capture is cut while new output arrives, and the file ends
/// up exactly as long as it was when the watch last read it.
#[test]
fn bash_watch_reads_a_capture_replaced_by_one_of_the_same_size() {
    let subject = Subject::local("printf '%063d\\n' 0; sleep 300", HardKill::Default).ready();
    let paths = subject.paths();
    let size = std::fs::metadata(&paths.stdout).unwrap().len();
    assert_eq!(size, 64);
    let _hook = after_quiet_looks(move || {
        append(&paths.stdout, b"FINAL-MATCH");
        replace_artifact_with_tail(&paths, TaskArtifact::Stdout, size).unwrap();
        assert_eq!(std::fs::metadata(&paths.stdout).unwrap().len(), size);
    });
    let waited = subject
        .job(Some("FINAL-MATCH"))
        .wait(&crate::executor::JobCancellation::new())
        .unwrap();
    assert_eq!(
        waited.matched,
        Some(("FINAL-MATCH".into(), size - 11, Some("stdout")))
    );
}

/// A capture that can't be judged without opening it is read on every look.
#[test]
fn bash_watch_reads_an_unusual_capture_on_every_look() {
    let subject = Subject::local("echo ready; sleep 300", HardKill::Default).ready();
    let second_name = subject.dir.path().join("second-name");
    std::fs::hard_link(subject.paths().stdout, second_name).unwrap();
    assert_eq!(scans_in(&subject, 10), 10);
}

/// A read that fails once is repeated on the next look, although the capture
/// has not changed since.
#[test]
fn bash_watch_reads_again_after_a_failed_read() {
    let subject = Subject::local("echo ready; sleep 300", HardKill::Default).ready();
    let paths = subject.paths();
    // Reads are refused while a second record of the same task lies next to
    // its folder. The captures themselves stay as they are.
    let second_record = paths.session_dir.join(format!("{}.json", paths.task_id));
    let mut looks = 0;
    let _hook = on_park(move |_, _| {
        looks += 1;
        match looks {
            QUIET_LOOKS => {
                std::fs::write(&second_record, "{}").unwrap();
                append(&paths.stdout, b"FINAL-MATCH");
            }
            // The look before this one could not read the new output.
            6 => std::fs::remove_file(&second_record).unwrap(),
            _ => assert!(looks < QUIET_LOOKS, "the new output was never read"),
        }
        true
    });
    let waited = subject
        .job(Some("FINAL-MATCH"))
        .wait(&crate::executor::JobCancellation::new())
        .unwrap();
    assert_eq!(waited.reason, WaitReason::Matched);
}

/// Output longer than one page is read to its end without a pause, although
/// the capture's size stays the same meanwhile.
#[test]
fn bash_watch_reads_every_page_of_a_running_tasks_output() {
    let subject = Subject::local("echo ready; sleep 300", HardKill::Default).ready();
    append(&subject.paths().stdout, &vec![b'x'; 3 * 64 * 1024]);
    append(&subject.paths().stdout, b"FINAL-MATCH");
    let mut job = subject.job(Some("FINAL-MATCH"));
    job.limit_ms = 20_000;
    let _hook = on_park(|_, _| panic!("unread output is left"));
    let waited = job.wait(&crate::executor::JobCancellation::new()).unwrap();
    assert_eq!(waited.reason, WaitReason::Matched);
}

/// A disk that stops answering ends the wait after one bounded access. Reading
/// the pages as well would wait for the same disk again.
#[test]
fn bash_watch_does_not_read_after_a_stalled_size_check() {
    let subject = Subject::local("echo ready; sleep 300", HardKill::Default).ready();
    let dir = subject.paths().dir;
    let stall = std::rc::Rc::new(std::cell::RefCell::new(None));
    let _io = crate::bounded_io::enter(Some(
        crate::bounded_io::Budget::after(PATIENCE).with_access_budget(Duration::from_millis(500)),
    ));
    let _hook = after_quiet_looks({
        let stall = stall.clone();
        move || *stall.borrow_mut() = Some(crate::bounded_io::stall_helper(&dir))
    });
    let before = scans();
    let waited = subject
        .job(Some("NEVER"))
        .wait(&crate::executor::JobCancellation::new())
        .unwrap();
    assert_eq!(waited.reason, WaitReason::Timeout);
    assert_eq!(scans() - before, 1);
}

/// How a watched task ends in the table below.
#[derive(Clone, Copy, Debug)]
enum End {
    Exit,
    Kill,
    Timeout,
    RemoteEnd,
}

/// Every way a task can end is seen by the first look after the registry has
/// recorded it, with and without a pattern, and by a wait resumed after a
/// restart too. That look also reads the captures one last time, although
/// nothing has changed in them.
#[test]
fn bash_watch_sees_every_end_on_the_next_look() {
    let gated = format!(
        "echo ready; {}; exit 7",
        crate::test_gate::gate("release", "sleep 0.02")
    );
    for (end, status) in [
        (End::Exit, BgTaskStatus::Failed),
        (End::Kill, BgTaskStatus::Killed),
        (End::Timeout, BgTaskStatus::TimedOut),
        (End::RemoteEnd, BgTaskStatus::Completed),
    ] {
        for (pattern, resumed) in [(None, false), (Some("NEVER"), false), (Some("NEVER"), true)] {
            let subject = match end {
                End::Exit | End::Kill => Subject::local(&gated, HardKill::Default).ready(),
                End::Timeout => {
                    Subject::local(&gated, HardKill::After(Duration::from_secs(3))).ready()
                }
                End::RemoteEnd => Subject::remote(),
            };
            let mut job = subject.job(pattern);
            if resumed {
                job.yield_signal = Some(resumed_signal(subject.dir.path(), job.budget));
            }
            let (registry, task_id) = (subject.registry.clone(), subject.task_id.clone());
            let release = subject.dir.path().join("release");
            let last_scan = std::rc::Rc::new(std::cell::Cell::new(0));
            let _hook = after_quiet_looks({
                let last_scan = last_scan.clone();
                move || {
                    match end {
                        End::Exit => std::fs::write(release, "").unwrap(),
                        End::Kill => drop(registry.kill(&task_id, SESSION)),
                        End::Timeout => {}
                        End::RemoteEnd => registry
                            .test_task(&task_id)
                            .unwrap()
                            .test_state()
                            .lock()
                            .unwrap()
                            .metadata_mut()
                            .mark_terminal(BgTaskStatus::Completed, Some(0), None),
                    }
                    wait_for_end(&registry, &task_id);
                    last_scan.set(scans());
                }
            });
            let case = format!("{end:?} pattern={pattern:?} resumed={resumed}");
            let waited = job
                .wait(&crate::executor::JobCancellation::new())
                .expect(&case);
            assert_eq!(waited.reason, WaitReason::Exited, "{case}");
            let snapshot = job.observed_status(0).unwrap();
            assert_eq!(snapshot.info.status, status, "{case}");
            if pattern.is_some() {
                assert!(scans() > last_scan.get(), "no last scan: {case}");
            }
        }
    }
}

/// Output printed right before the exit is matched, not lost to the exit.
#[test]
fn bash_watch_matches_the_last_output_of_a_task_that_has_ended() {
    let gate = crate::test_gate::gate("release", "sleep 0.02");
    let command = format!("echo ready; {gate}; printf FINAL-MATCH; exit 7");
    let subject = Subject::local(&command, HardKill::Default).ready();
    let (registry, task_id) = (subject.registry.clone(), subject.task_id.clone());
    let release = subject.dir.path().join("release");
    let _hook = after_quiet_looks(move || {
        std::fs::write(release, "").unwrap();
        wait_for_end(&registry, &task_id);
    });
    let waited = subject
        .job(Some("FINAL-MATCH"))
        .wait(&crate::executor::JobCancellation::new())
        .unwrap();
    assert_eq!(waited.reason, WaitReason::Matched);
}

/// A watch that may only observe a task this process hasn't loaded reads the
/// saved record. Nothing but the exit marker says that the command has ended.
#[test]
fn bash_watch_observing_a_saved_task_sees_its_exit_marker_on_the_next_look() {
    for pattern in [None, Some("NEVER")] {
        let dir = tempfile::tempdir().unwrap();
        let task_id = "bash-0123456789abcdef";
        let layout = create_task_layout(dir.path(), SESSION, task_id).unwrap();
        let mut metadata = PersistedTask::starting(
            task_id.into(),
            SESSION.into(),
            "sleep 300".into(),
            dir.path().into(),
            Some(dir.path().into()),
            None,
            false,
            false,
        );
        metadata.status = BgTaskStatus::Running;
        write_task_at(&layout, &metadata).unwrap();
        for path in [&layout.paths.stdout, &layout.paths.stderr] {
            std::fs::write(path, "").unwrap();
        }
        let registry = BgTaskRegistry::default();
        let mut job = watch_job(&registry, task_id, dir.path(), pattern);
        job.observation_only = true;
        assert_eq!(
            job.observed_status(0).unwrap().info.status,
            BgTaskStatus::Running
        );
        let exit = layout.paths.exit.clone();
        let _hook = after_quiet_looks(move || std::fs::write(exit, "7\n").unwrap());
        let waited = job.wait(&crate::executor::JobCancellation::new()).unwrap();
        assert_eq!(waited.reason, WaitReason::Exited, "{pattern:?}");
        assert_eq!(job.observed_status(0).unwrap().exit_code, Some(7));
    }
}

/// The signal of a held watch that a new process has taken up again.
fn resumed_signal(root: &std::path::Path, budget: ReplyBudget) -> Arc<YieldSignal> {
    let ctx = Arc::new(crate::test_context(
        Box::new(crate::parser::TreeSitterProvider::new()),
        crate::config::Config {
            project_root: Some(root.into()),
            storage_dir: Some(root.join("storage")),
            ..Default::default()
        },
    ));
    let request =
        serde_json::from_value(json!({"id":"resumed", "command":"bash_watch", "task_id":"task"}))
            .unwrap();
    let signal = Arc::new(YieldSignal::default());
    restart::recover_watch_hold(
        &signal,
        restart::WatchRow {
            key: crate::db::call_ledger::Key {
                carrier: "test".into(),
                call_key: "resumed".into(),
            },
            event_id: "event".into(),
        },
        false,
        restart::WatchWait::new(ctx, request, budget, MAX_WATCH_TIMEOUT_MS),
    );
    assert!(restart::watch_is_held(&signal));
    signal
}
