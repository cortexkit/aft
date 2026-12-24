//! A route bind that needs nothing but the settings in force may start ahead
//! of one that waits for exclusive use of the root. Nothing else may, never
//! beside a running exclusive bind, and not for longer than `BIND_PASS_LIMIT`.

use std::sync::Arc;
use std::time::Duration;

use super::test_support::test_executor;
use super::*;
use crate::config::Config;
use crate::context::AppContext;
use crate::parser::TreeSitterProvider;
#[allow(unused_imports)]
use aft_base::executor::tests::*;

const WAIT: Duration = Duration::from_secs(30);

fn test_ctx() -> Arc<AppContext> {
    Arc::new(AppContext::new(
        Box::new(TreeSitterProvider::new()),
        Config::default(),
    ))
}

/// The jobs of one root in the order they ran, as `name` or `name/shared` for
/// a bind attempt that held the root only together with others.
type RunLog = Arc<Mutex<Vec<String>>>;

struct Fixture {
    executor: Executor,
    root: ProjectRootId,
    log: RunLog,
    _dir: tempfile::TempDir,
}

/// A read that keeps its root from exclusive use until it is released.
struct HeldRead {
    response: oneshot::Receiver<Response>,
    release: Sender<()>,
}

impl HeldRead {
    fn finish(self) {
        self.release.send(()).expect("the read is still running");
        assert!(recv_async(self.response, "held read").success);
    }
}

impl Fixture {
    fn new(label: &str) -> Self {
        let executor = test_executor(6, 3, 4, 2);
        let (dir, root) = test_root(label);
        assert!(executor.register_actor(root.clone(), test_ctx()));
        Self {
            executor,
            root,
            log: RunLog::default(),
            _dir: dir,
        }
    }

    fn hold_read(&self) -> HeldRead {
        let (started_tx, started_rx) = crossbeam_channel::bounded(1);
        let (release, release_rx) = crossbeam_channel::bounded::<()>(1);
        let response = self.executor.submit_async(
            self.root.clone(),
            Lane::PureRead,
            "held-read".into(),
            Box::new(move |_| {
                started_tx.send(()).unwrap();
                let _ = release_rx.recv();
                ok("held-read")
            }),
        );
        started_rx.recv_timeout(WAIT).expect("the read starts");
        HeldRead { response, release }
    }

    /// A bind that changes the root, so it needs the root for itself.
    fn changing_bind(&self, name: &str) -> oneshot::Receiver<Response> {
        self.bind(name, true)
    }

    /// A bind that finds the root as it wants it.
    fn unchanged_bind(&self, name: &str) -> oneshot::Receiver<Response> {
        self.bind(name, false)
    }

    fn bind(&self, name: &str, changes: bool) -> oneshot::Receiver<Response> {
        let id = format!("subc-bind-{name}");
        let (log, name, reply) = (Arc::clone(&self.log), name.to_string(), id.clone());
        let job = move |_: &AppContext| {
            let shared = current_bind_gate_is_shared();
            let suffix = if shared { "/shared" } else { "" };
            log.lock().push(format!("{name}{suffix}"));
            if changes && request_exclusive_rerun() {
                return Response::error(&reply, "configure_needs_exclusive", "rerun");
            }
            ok(reply.clone())
        };
        self.executor
            .submit_bind_cancellable_async(self.root.clone(), id, Arc::new(job))
            .0
    }

    fn edit(&self, name: &str) -> oneshot::Receiver<Response> {
        let (log, name) = (Arc::clone(&self.log), name.to_string());
        self.executor.submit_async(
            self.root.clone(),
            Lane::Mutating,
            name.clone(),
            Box::new(move |_| {
                log.lock().push(name.clone());
                ok(name)
            }),
        )
    }

    /// Wait until the bind has been sent back and waits for exclusive use.
    fn wait_until_waiting(&self, name: &str) {
        let deadline = Instant::now() + WAIT;
        while !self.waits_for_exclusive_use(name) {
            assert!(Instant::now() < deadline, "{name} never waited");
            thread::sleep(Duration::from_millis(2));
        }
    }

    fn waits_for_exclusive_use(&self, name: &str) -> bool {
        // Its attempt beside the read ended without an answer and it is back
        // in the queue.
        self.log().contains(&format!("{name}/shared"))
            && self.executor.inner.state.lock().actors[&self.root]
                .has_queued_mutating_job(&format!("subc-bind-{name}"))
    }

    fn passed_since(&self, name: &str) -> Option<Instant> {
        self.executor
            .bind_passed_since_for_test(&self.root, &format!("subc-bind-{name}"), |since| *since)
            .expect("the bind is queued")
    }

    /// Return once the scheduler has looked at everything submitted so far: a
    /// bind of another root, submitted now, has been answered.
    fn settle(&self) {
        let (_dir, root) = test_root("bind-passing-settle");
        assert!(self.executor.register_actor(root.clone(), test_ctx()));
        let (answer, _) = self.executor.submit_bind_cancellable_async(
            root,
            "subc-bind-settle".into(),
            Arc::new(|_: &AppContext| ok("settle")),
        );
        assert!(recv_async(answer, "settling bind").success);
    }

    fn log(&self) -> Vec<String> {
        self.log.lock().clone()
    }
}

#[test]
fn unchanged_binds_pass_a_waiting_exclusive_bind_which_still_goes_first_once_it_can() {
    let fixture = Fixture::new("bind-passes-waiting-bind");
    let read = fixture.hold_read();
    let changing = fixture.changing_bind("changing");
    fixture.wait_until_waiting("changing");
    assert_eq!(fixture.passed_since("changing"), None);

    let mut first = fixture.unchanged_bind("first");
    let first = try_recv_within(&mut first, WAIT).expect("answered while the read runs");
    assert!(first.success);
    let since = fixture.passed_since("changing").expect("it was passed");
    let mut second = fixture.unchanged_bind("second");
    assert!(
        try_recv_within(&mut second, WAIT)
            .expect("answered while the read runs")
            .success
    );
    assert_eq!(
        fixture.passed_since("changing"),
        Some(since),
        "the time runs from the first bind that passed"
    );

    read.finish();
    assert!(recv_async(changing, "changing bind").success);
    assert_eq!(
        fixture.log(),
        [
            "changing/shared",
            "first/shared",
            "second/shared",
            "changing"
        ]
    );
}

/// Every bind that needs the root for itself runs in arrival order, although
/// each one's first attempt passes those that arrived before it. An edit that
/// waits in the same lane runs after them, as it always has.
#[test]
fn exclusive_binds_keep_their_arrival_order_and_an_edit_does_not_pass() {
    let fixture = Fixture::new("bind-passing-order");
    let read = fixture.hold_read();
    let one = fixture.changing_bind("one");
    fixture.wait_until_waiting("one");
    let edit = fixture.edit("edit");
    let two = fixture.changing_bind("two");
    fixture.wait_until_waiting("two");
    let three = fixture.changing_bind("three");
    fixture.wait_until_waiting("three");
    fixture.settle();
    assert_eq!(fixture.log(), ["one/shared", "two/shared", "three/shared"]);

    read.finish();
    for bind in [one, two, three] {
        assert!(recv_async(bind, "exclusive bind").success);
    }
    assert!(recv_async(edit, "edit").success);
    assert_eq!(fixture.log()[3..], ["one", "two", "three", "edit"]);
}

#[test]
fn no_bind_passes_one_that_was_passed_for_the_whole_limit() {
    let fixture = Fixture::new("bind-passing-limit");
    let read = fixture.hold_read();
    let changing = fixture.changing_bind("changing");
    fixture.wait_until_waiting("changing");
    let limit_ago = Instant::now()
        .checked_sub(BIND_PASS_LIMIT)
        .expect("monotonic clock is older than the limit");
    fixture
        .executor
        .bind_passed_since_for_test(&fixture.root, "subc-bind-changing", |since| {
            *since = Some(limit_ago)
        })
        .expect("the bind is queued");

    let late = fixture.unchanged_bind("late");
    fixture.settle();
    assert_eq!(fixture.log(), ["changing/shared"], "the late bind waits");

    read.finish();
    assert!(recv_async(changing, "changing bind").success);
    assert!(recv_async(late, "late bind").success);
    assert_eq!(fixture.log(), ["changing/shared", "changing", "late"]);
}

#[test]
fn no_bind_starts_beside_a_running_exclusive_bind() {
    let fixture = Fixture::new("bind-passing-running");
    let (started_tx, started_rx) = crossbeam_channel::bounded(1);
    let (release_tx, release_rx) = crossbeam_channel::bounded::<()>(1);
    let (running, _) = fixture.executor.submit_bind_cancellable_async(
        fixture.root.clone(),
        "subc-bind-running".into(),
        Arc::new(move |_: &AppContext| {
            assert!(!current_bind_gate_is_shared());
            started_tx.send(()).unwrap();
            let _ = release_rx.recv();
            ok("running")
        }),
    );
    started_rx.recv_timeout(WAIT).expect("the bind starts");
    let next = fixture.unchanged_bind("next");
    fixture.settle();
    assert!(fixture.log().is_empty(), "the next bind waits");
    release_tx.send(()).unwrap();
    assert!(recv_async(running, "running bind").success);
    assert!(recv_async(next, "next bind").success);
}
