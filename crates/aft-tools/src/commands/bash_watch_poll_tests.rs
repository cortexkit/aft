use super::*;
use crate::executor::JobCancellation;
use aft_engine::test_bridge::bash_remote::ReplyBudgetTestExt as _;
use std::cell::{Cell, RefCell};
use std::io::Write;
use std::rc::Rc;

const SESSION: &str = "watch-poll";
const WINDOW: Duration = Duration::from_millis(MAX_WATCH_TIMEOUT_MS);

type PollHook = Box<dyn FnMut(Duration, bool) -> bool>;

thread_local! {
    static HOOK: RefCell<Option<PollHook>> = const { RefCell::new(None) };
    static SCANS: Cell<usize> = const { Cell::new(0) };
}

/// Counts the looks on this thread that read the captures.
pub(super) fn count_scan() {
    SCANS.with(|scans| scans.set(scans.get() + 1));
}

pub(super) fn scans() -> usize {
    SCANS.with(Cell::get)
}

pub(super) fn before_park(pause: Duration, requested: bool) -> bool {
    let skip_park = HOOK.with(|hook| {
        hook.borrow_mut()
            .as_mut()
            .is_some_and(|hook| hook(pause, requested))
    });
    requested || skip_park
}

pub(super) struct HookGuard;

impl Drop for HookGuard {
    fn drop(&mut self) {
        HOOK.with(|hook| hook.replace(None));
    }
}

pub(super) fn on_park(hook: impl FnMut(Duration, bool) -> bool + 'static) -> HookGuard {
    HOOK.with(|slot| assert!(slot.borrow_mut().replace(Box::new(hook)).is_none()));
    HookGuard
}

struct RunningWatch {
    job: WatchJob,
    _dir: tempfile::TempDir,
}

impl RunningWatch {
    fn new() -> Self {
        use crate::bash_background::{BashShell, HardKill, TaskSlot};
        use crate::sandbox_spawn::SpawnPlan;

        let dir = tempfile::tempdir().unwrap();
        let registry = BgTaskRegistry::default();
        let task_id = registry
            .spawn_with_shell_in_slot(
                SpawnPlan::Unsandboxed,
                "sleep 30",
                BashShell::Bash,
                "/bin/bash".into(),
                SESSION.into(),
                dir.path().into(),
                Default::default(),
                HardKill::After(Duration::from_secs(30)),
                None,
                dir.path().into(),
                TaskSlot::Background { max: 1 },
                true,
                false,
                Some(dir.path().into()),
            )
            .unwrap();
        let now = Instant::now();
        Self {
            job: WatchJob {
                registry,
                task_id,
                session: SESSION.into(),
                pattern: None,
                limit_ms: MAX_WATCH_TIMEOUT_MS,
                worker: true,
                hints: crate::bash_background::BashHintNames::CATALOG,
                worker_limit_ms: MAX_WATCH_TIMEOUT_MS,
                primary_cap_ms: 120_000,
                budget: ReplyBudget::with_deadline(now, now + WINDOW),
                observation_only: false,
                storage_dir: dir.path().into(),
                project_root: Some(dir.path().into()),
                yield_signal: None,
            },
            _dir: dir,
        }
    }

    fn start_at_grown_interval(&mut self) {
        let started = Instant::now() - Duration::from_secs(121);
        self.job.budget = ReplyBudget::with_deadline(started, started + WINDOW);
    }
}

impl Drop for RunningWatch {
    fn drop(&mut self) {
        let _ = self.job.registry.kill(&self.job.task_id, SESSION);
    }
}

fn paused_clock() -> Rc<tokio::runtime::Runtime> {
    Rc::new(
        tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .start_paused(true)
            .build()
            .unwrap(),
    )
}

#[test]
fn bash_watch_worker_reserves_half_a_short_client_window() {
    let mut watch = RunningWatch::new();
    let clock = paused_clock();
    let _entered = clock.enter();
    let started = tokio::time::Instant::now().into_std();
    let client_window = Duration::from_millis(800);
    let wall_ms = 10_000;
    let envelope = json!({"deadline_ms": wall_ms + client_window.as_millis() as u64});
    watch.job.budget =
        ReplyBudget::from_clocks(started, &envelope, started, wall_ms).with_runtime_clock();
    let cutoff = Duration::from_millis(400);
    let _hook = on_park({
        let clock = clock.clone();
        move |pause, _| {
            assert!(!pause.is_zero());
            clock.block_on(tokio::time::advance(pause));
            assert!(tokio::time::Instant::now().into_std() <= started + cutoff);
            true
        }
    });

    let result = watch.job.wait(&JobCancellation::new()).unwrap();
    assert_eq!(result.reason, WaitReason::Timeout);
    assert_eq!(result.limit_ms, 400);
    assert_eq!(result.elapsed_ms, 400);

    // Reply preparation can use the reserved time without being reported late.
    clock.block_on(tokio::time::advance(client_window - cutoff));
    assert_eq!(watch.job.budget.client_deadline_overrun(), None);
    let late = Duration::from_millis(1);
    clock.block_on(tokio::time::advance(late));
    assert_eq!(watch.job.budget.client_deadline_overrun(), Some(late));
}

#[test]
fn bash_watch_thirty_minute_watch_polls_at_the_grown_intervals() {
    let mut watch = RunningWatch::new();
    let clock = paused_clock();
    let _entered = clock.enter();
    let started = tokio::time::Instant::now().into_std();
    watch.job.budget = ReplyBudget::with_deadline(started, started + WINDOW).with_runtime_clock();
    let polls = Rc::new(Cell::new(0));
    let _hook = on_park({
        let (clock, polls) = (clock.clone(), polls.clone());
        move |pause, _| {
            let expected_ms = match polls.get() {
                0..=49 => 100,
                50..=149 => 250,
                150..=329 => 500,
                330..=2009 => 1_000,
                _ => panic!("watch kept polling past its deadline"),
            };
            assert_eq!(pause, Duration::from_millis(expected_ms));
            polls.set(polls.get() + 1);
            clock.block_on(tokio::time::advance(pause));
            true
        }
    });

    let result = watch.job.wait(&JobCancellation::new()).unwrap();
    assert_eq!(result.reason, WaitReason::Timeout);
    assert_eq!(polls.get(), 2010);
}

#[test]
fn bash_watch_matches_new_output_on_the_next_100ms_poll_even_after_two_minutes() {
    let mut watch = RunningWatch::new();
    watch.start_at_grown_interval();
    watch.job.pattern = Some(WaitPattern::Substring(
        regex::bytes::Regex::new("ready").unwrap(),
        5,
    ));
    let output = watch.job.observed_status(0).unwrap().output_path.unwrap();
    let mut first = true;
    let _hook = on_park(move |pause, _| {
        assert!(std::mem::take(&mut first), "the next poll missed the match");
        assert_eq!(pause, Duration::from_millis(100));
        std::fs::OpenOptions::new()
            .append(true)
            .open(&output)
            .unwrap()
            .write_all(b"ready\n")
            .unwrap();
        true
    });

    let result = watch.job.wait(&JobCancellation::new()).unwrap();
    assert_eq!(result.reason, WaitReason::Matched);
    assert_eq!(result.matched, Some(("ready".into(), 0, Some("stdout"))));
}

fn interrupt_grown_pause(
    mut watch: RunningWatch,
    signal: Arc<YieldSignal>,
    interrupt: impl FnOnce(&YieldSignal, &JobCancellation),
) -> Option<Waited> {
    watch.start_at_grown_interval();
    watch.job.yield_signal = Some(signal.clone());
    let token = JobCancellation::new();
    let worker_token = token.clone();
    let (park_tx, parked) = mpsc::sync_channel(1);
    let (done, result) = mpsc::channel();
    let waiter = std::thread::spawn(move || {
        let mut park_tx = Some(park_tx);
        let _hook = on_park(move |pause, requested| {
            // The predicate has been read under the wait lock. A request from
            // the other thread must notify, not just set the predicate.
            if let Some(tx) = park_tx.take() {
                tx.send((pause, requested)).unwrap();
            }
            false
        });
        done.send(watch.job.wait(&worker_token)).unwrap();
    });

    let pause = parked.recv_timeout(Duration::from_secs(5));
    let started = Instant::now();
    interrupt(&signal, &token);
    let finished =
        result.recv_timeout(Duration::from_millis(200).saturating_sub(started.elapsed()));
    if finished.is_err() {
        token.request_cancel();
    }
    waiter.join().unwrap();
    assert_eq!(pause.unwrap(), (Duration::from_secs(1), false));
    finished.expect("watch did not wake within 200 ms")
}

#[test]
fn bash_watch_yield_wakes_a_thirty_minute_watch_within_200ms() {
    let result = interrupt_grown_pause(RunningWatch::new(), Arc::default(), |signal, _| {
        assert!(signal.request());
    })
    .unwrap();
    assert_eq!(result.reason, WaitReason::Timeout);
    assert_eq!(result.limit_ms, MAX_WATCH_TIMEOUT_MS);
}

#[test]
fn bash_watch_yield_wakes_the_new_waiter_when_a_signal_is_reused() {
    let mut watch = RunningWatch::new();
    let signal = Arc::new(YieldSignal::default());
    watch.job.yield_signal = Some(signal.clone());
    let now = Instant::now();
    watch.job.budget = ReplyBudget::with_deadline(now, now);
    let first_token = JobCancellation::new();
    let first = watch.job.wait(&first_token).unwrap();
    assert_eq!(first.reason, WaitReason::Timeout);

    let second = interrupt_grown_pause(watch, signal, |signal, _| {
        assert!(signal.request());
    })
    .unwrap();
    assert_eq!(second.reason, WaitReason::Timeout);
    assert!(!first_token.cancel_already_requested());
}

#[test]
fn bash_watch_cancellation_wakes_a_grown_pause_within_200ms() {
    let result = interrupt_grown_pause(RunningWatch::new(), Arc::default(), |_, token| {
        token.request_cancel();
    });
    assert!(result.is_none());
}
