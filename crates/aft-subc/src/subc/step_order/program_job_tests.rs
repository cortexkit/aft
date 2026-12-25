//! Build-server jobs of a Code Mode program wait for the calls of the session
//! the program works for.

use super::build_job::JOB_MAX_WAIT;
use super::tests::{body, frame_on, only_wait_log, poll_ready};
use super::*;
use crate::subc::run_scope::RunScopes;
use crate::subc::{codemode, control_flags, mpsc, readiness, test_support, DispatchPathMetrics};
use serde_json::json;
use std::task::Poll;
use subc_protocol::call_mode::CallMode;

const HEAD: u16 = 1;
const PROGRAM: u16 = 9;

fn local() -> Value {
    json!({"command": "git commit && write file"})
}

fn job() -> Value {
    json!({"command": "cargo test", "runon": "linux"})
}

/// A gate with one session and one of its programs. A call's number is both
/// its arrival number on the connection and its correlation id.
struct Session {
    order: StepOrder,
    head: RouteIdentity,
    run: RouteIdentity,
    runs: RunScopes,
    _control: mpsc::Receiver<crate::subc::WriterFrame>,
}

impl Session {
    fn new(kind: &str) -> Self {
        let (_dir, root) = test_support::test_root("program-job");
        let route = |session: &str, mode, scope| {
            let mut route = test_support::route_identity(&root, session);
            let data = Arc::get_mut(&mut route.0).unwrap();
            data.role = RouteRole::ToolProviderV1;
            data.call_mode = mode;
            data.scope = Some(serde_json::from_value(scope).unwrap());
            route
        };
        let owner = json!({"kind": "reserved", "module_id": "prefrontal"});
        let scope = json!({
            "owner": owner, "ref": "session", "scope_epoch": 3, "kind": kind,
            "attributes": if kind == "head" { json!({"agent_id": "agent"}) } else { json!({}) },
            "owner_authorized": true,
        });
        let acts_as = if kind == "head" {
            "agent_id"
        } else {
            "on_behalf_of_agent"
        };
        let run = json!({
            "owner": owner, "ref": "run", "scope_epoch": 1, "kind": "ephemeral",
            "attributes": {acts_as: "agent", "run_id": "run-1"},
            "parent": {"owner": owner, "ref": "session", "scope_epoch": 3},
            "parent_state": "linked", "owner_authorized": true,
        });
        let (writer, control) = mpsc::channel(1);
        Self {
            order: StepOrder::default(),
            head: route("session", CallMode::Classic, scope),
            run: route("program", CallMode::Codemode, run),
            runs: RunScopes::new(Arc::new(readiness::DaemonControl::new(
                writer,
                Arc::new(DispatchPathMetrics::new()),
                crate::subc::PROTOCOL_VERSION,
                vec![],
                vec![],
                Default::default(),
                200,
            ))),
            _control: control,
        }
    }

    fn frame(channel: u16, number: u64, body: Value) -> DecodedFrame {
        let mut frame = frame_on(channel, number, body);
        frame.phase_trace = frame.phase_trace.with_arrival_order(number);
        frame
    }

    /// A call of the session itself, without a step.
    fn call_as(&self, owner: &RouteIdentity, number: u64, name: &str, args: Value) {
        let call = Self::frame(HEAD, number, json!({"name": name, "arguments": args}));
        assert!(matches!(
            self.order.admit(call, Some(owner)),
            Admission::Ready(_)
        ));
    }

    fn call(&self, number: u64, name: &str, args: Value) {
        self.call_as(&self.head, number, name, args);
    }

    /// A call of the program, taken through the frame loop's own steps.
    fn program_call(&self, number: u64, name: &str, args: Value) -> Admission {
        let call = json!({"name": name, "arguments": args});
        let frame = Self::frame(PROGRAM, number, call.clone());
        let Admission::Ready(frame) = self.order.admit(frame, Some(&self.run)) else {
            panic!("a program's call carries no step");
        };
        self.runs.note_call(&self.run, &frame);
        match self.order.admit_program_job(frame, &self.effective(&call)) {
            Ok(()) => Admission::Wait,
            Err(frame) => Admission::Ready(frame),
        }
    }

    fn effective(&self, call: &Value) -> RouteIdentity {
        let program = route_key(PROGRAM, 1);
        let routes = HashMap::from([
            (route_key(HEAD, 1), self.head.clone()),
            (program, self.run.clone()),
        ]);
        let admission = codemode::admit(&routes, program, Some(call), |_| {
            Some(Ok(codemode::EffectiveSavedPolicy::default()))
        });
        match admission {
            codemode::Admission::Owner(effective) => effective,
            _ => panic!("the program's owner is bound"),
        }
    }

    fn waits(&self, number: u64) -> bool {
        matches!(self.program_call(number, "bash", job()), Admission::Wait)
    }

    fn end(&self, number: u64) {
        self.order.terminal_reply(route_key(HEAD, 1), number);
    }
}

#[tokio::test(start_paused = true)]
async fn a_programs_job_starts_after_the_running_local_command_of_its_session() {
    for kind in ["head", "worker"] {
        let session = Session::new(kind);
        session.call(1, "bash", local());
        session
            .order
            .shell_started(route_key(HEAD, 1), 1, false, "bash-1");
        assert!(session.waits(2), "{kind}");
        assert!(session.waits(3), "{kind}");
        tokio::time::advance(Duration::from_secs(4)).await;
        assert!(poll_ready(&session.order).is_pending(), "{kind}");
        session.end(1);
        let mut started = Vec::new();
        for _ in 0..2 {
            let job = session.order.next_ready().await;
            assert_eq!(job.phase_trace.step_wait(), Duration::from_secs(4));
            started.push(job.frame.header.corr);
        }
        started.sort_unstable();
        assert_eq!(started, [2, 3], "{kind}");
        let overtaken = session.order.overtaken_calls(route_key(PROGRAM, 1), 2);
        assert!(overtaken.is_empty(), "{kind}");
        assert!(session.order.registry.lock().unwrap().writers.is_empty());
        assert!(!session.waits(4), "{kind}: nothing is left to wait for");
    }
}

#[tokio::test(start_paused = true)]
async fn a_programs_job_goes_on_at_the_limit_and_names_what_it_overtook() {
    let session = Session::new("head");
    // A command of an earlier step that has run for a long time still counts.
    session.call(1, "bash", local());
    session
        .order
        .shell_started(route_key(HEAD, 1), 1, false, "bash-1");
    tokio::time::advance(RECENT_IDLE * 3).await;
    assert!(poll_ready(&session.order).is_pending());

    assert!(session.waits(2));
    tokio::time::advance(JOB_MAX_WAIT - Duration::from_millis(1)).await;
    assert!(poll_ready(&session.order).is_pending());
    tokio::time::advance(Duration::from_millis(1)).await;
    assert_eq!(poll_ready(&session.order), Poll::Ready(2));
    let report = only_wait_log();
    assert!(
        report
            .contains("waited_ms=60000 release=deadline blockers=[1:bash:writes:foreground:local")
            && report.contains("task=bash-1"),
        "{report}"
    );

    // What the job's answer is made from.
    let calls = session.order.overtaken_calls(route_key(PROGRAM, 1), 2);
    assert_eq!(calls.len(), 1);
    assert!(!calls[0].is_finished());
    session.order.terminal_reply(route_key(PROGRAM, 1), 2);
    session.end(1);
    assert!(calls[0].is_finished());
}

#[tokio::test(start_paused = true)]
async fn a_programs_job_waits_only_for_calls_from_before_the_program() {
    let session = Session::new("head");
    let read = session.program_call(2, "read", json!({"path": "a"}));
    assert!(matches!(read, Admission::Ready(_)));
    session.call(3, "bash", local());
    assert!(
        !session.waits(4),
        "the command came after the program began"
    );
}

#[tokio::test(start_paused = true)]
async fn a_programs_job_does_not_wait_for_background_commands() {
    let session = Session::new("head");
    session.call(1, "bash", json!({"command": "watch", "background": true}));
    session
        .order
        .shell_started(route_key(HEAD, 1), 1, true, "bash-1");
    // This one was moved to the background after it had started.
    session.call(2, "bash", local());
    session.order.moved_to_background(route_key(HEAD, 1), 2);
    session.end(2);
    assert!(!session.waits(3));

    tokio::time::advance(RECENT_IDLE).await;
    assert!(poll_ready(&session.order).is_pending());
    let registry = session.order.registry.lock().unwrap();
    assert!(registry.writers.is_empty(), "a lost call is forgotten");
}

#[tokio::test(start_paused = true)]
async fn a_programs_job_does_not_wait_for_another_session_or_for_calls_that_change_nothing() {
    let session = Session::new("head");
    let mut other = test_support::route_identity(&session.head.root, "another-session");
    Arc::get_mut(&mut other.0).unwrap().role = RouteRole::ToolProviderV1;
    session.call_as(&other, 1, "bash", local());
    session.call(2, "read", json!({"path": "a"}));
    session.call(3, "bash", job());
    assert!(!session.waits(4));
}

#[tokio::test(start_paused = true)]
async fn a_programs_other_calls_and_its_own_commands_hold_nothing_up() {
    let session = Session::new("head");
    session.call(1, "edit", json!({}));
    let own = session.program_call(2, "bash", local());
    assert!(matches!(own, Admission::Ready(_)));
    assert!(session.waits(3));
    session.end(1);
    // The program's own command still runs.
    assert_eq!(poll_ready(&session.order), Poll::Ready(3));
}

#[tokio::test(start_paused = true)]
async fn a_programs_job_does_not_wait_for_a_call_with_a_malformed_step() {
    let session = Session::new("head");
    let call = json!({"name": "bash", "arguments": local(), "step": null});
    let call = Session::frame(HEAD, 1, call);
    let admission = session.order.admit(call, Some(&session.head));
    assert!(matches!(admission, Admission::Invalid(_, _)));
    // The refusal passes the same place as every other reply.
    session.order.reply(route_key(HEAD, 1), 1, FrameType::Error);
    assert!(session.order.registry.lock().unwrap().writers.is_empty());
    assert!(!session.waits(2));
}

#[tokio::test(start_paused = true)]
async fn a_programs_job_waits_for_a_command_that_carries_a_step() {
    let session = Session::new("head");
    let step = CallStep::new("msg", 0, vec![], vec![]);
    let call = Session::frame(HEAD, 1, body("bash", local(), &step));
    let admission = session.order.admit(call, Some(&session.head));
    assert!(matches!(admission, Admission::Ready(_)));
    assert!(session.waits(2));
    session.end(1);
    assert_eq!(poll_ready(&session.order), Poll::Ready(2));
}

#[tokio::test(start_paused = true)]
async fn a_program_whose_run_is_unknown_does_not_wait() {
    let session = Session::new("head");
    session.call(1, "bash", local());
    let call = json!({"name": "bash", "arguments": job()});
    let frame = Session::frame(PROGRAM, 2, call.clone());
    let effective = session.effective(&call);
    assert!(session.order.admit_program_job(frame, &effective).is_err());
}

#[tokio::test(start_paused = true)]
async fn a_waiting_job_ends_with_its_run() {
    let session = Session::new("head");
    session.call(1, "bash", local());
    assert!(session.waits(2));
    let ended = session.order.end_scope(session.run.scope.as_ref().unwrap());
    assert_eq!(ended.len(), 1);
    assert_eq!(ended[0].header.corr, 2);
    assert_eq!(ended[0].header.flags, control_flags());
    session.end(1);
    assert!(poll_ready(&session.order).is_pending(), "must not start");
}
