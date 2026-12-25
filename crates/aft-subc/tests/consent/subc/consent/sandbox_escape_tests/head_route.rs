//! A worker's escape request can go to its head before the person's card.

use super::*;
use aft_base::config::SandboxWorkerEscapeRoute as Route;
use aft_subc::testing::consent::sandbox_escape::head_route::{
    self, HeadReply, HeadRoute, HeadWire, WireFailure,
};
use aft_subc::testing::PersistentCancelSignal;
use std::collections::VecDeque;

#[derive(Default)]
struct HeadState {
    calls: Vec<(HeadRoute, Value)>,
    replies: VecDeque<Option<Value>>,
    cancels: VecDeque<Option<Value>>,
    /// Refusals for the next requests, one per request.
    admission_refusals: VecDeque<String>,
    lose_admission_reply: Option<tokio::sync::oneshot::Receiver<()>>,
    /// Holds back the reply of the next cancellation until it is released.
    cancel_gate: Option<tokio::sync::oneshot::Receiver<()>>,
}

/// Prefrontal's worker escape operations. A request or wait with no scripted
/// reply stays pending for its whole budget, as a head that has not answered.
#[derive(Clone, Default)]
struct FakeHead(Arc<StdMutex<HeadState>>);

impl FakeHead {
    fn methods(&self) -> Vec<String> {
        self.calls()
            .into_iter()
            .map(|(_, body)| body["method"].as_str().unwrap().to_owned())
            .collect()
    }

    fn calls(&self) -> Vec<(HeadRoute, Value)> {
        self.0.lock().unwrap().calls.clone()
    }
}

impl HeadWire for FakeHead {
    fn call(&self, route: HeadRoute, body: Value, timeout: Duration) -> HeadReply {
        let mut state = self.0.lock().unwrap();
        let is_cancel = body["method"] == "worker.escape_cancel";
        let is_request = body["method"] == "worker.escape_request";
        state.calls.push((route, body));
        if is_cancel {
            let reply = state
                .cancels
                .pop_front()
                .unwrap_or_else(|| Some(json!({"cancelled": true})));
            let gate = state.cancel_gate.take();
            return Box::pin(async move {
                if let Some(gate) = gate {
                    gate.await.unwrap();
                }
                reply.ok_or(WireFailure::Unavailable)
            });
        }
        if let Some(code) = is_request
            .then(|| state.admission_refusals.pop_front())
            .flatten()
        {
            return Box::pin(async move { Err(WireFailure::Refused(code)) });
        }
        if let Some(lose_reply) = is_request
            .then(|| state.lose_admission_reply.take())
            .flatten()
        {
            return Box::pin(async move {
                lose_reply.await.unwrap();
                Err(WireFailure::Unavailable)
            });
        }
        match state.replies.pop_front() {
            Some(reply) => Box::pin(async move { reply.ok_or(WireFailure::Unavailable) }),
            None => Box::pin(async move {
                tokio::time::sleep(timeout).await;
                Ok(json!({"state": "pending"}))
            }),
        }
    }
}

fn list_capability(listed: bool) {
    let provides = if listed {
        vec![head_route::CAPABILITY]
    } else {
        vec![]
    };
    let entry: subc_client_rs::CatalogEntry = serde_json::from_value(json!({
        "module_id": "prefrontal", "roles": [], "control_ops": [],
        "capabilities": {"provides": provides, "requires": [], "must_never_reach": []}
    }))
    .unwrap();
    head_route::observe_catalog(Some(&[entry]));
}

struct WireGuard;

impl Drop for WireGuard {
    fn drop(&mut self) {
        head_route::install_test_wire(None);
        list_capability(false);
    }
}

struct Case {
    route: Route,
    head: SandboxMode,
    listed: bool,
    replies: Vec<Option<Value>>,
}

impl Default for Case {
    fn default() -> Self {
        Self {
            route: Route::Head,
            // Today's defaults: heads at credentials, this worker at strict.
            head: SandboxMode::Credentials,
            listed: true,
            replies: Vec::new(),
        }
    }
}

type Running = tokio::task::JoinHandle<Option<(Response, Option<String>)>>;

struct Started {
    f: Fixture,
    fake: FakeHead,
    worker: RouteIdentity,
    arguments: Value,
    _guard: WireGuard,
}

fn start(case: Case) -> Started {
    let f = fixture(FakeCingulate::up());
    head(&f);
    let worker = escape_worker(&f);
    f.ctx.update_config(|config| {
        config.sandbox.worker_escape_route = case.route;
        config.sandbox.profile.head = case.head;
        config.sandbox.profile_explicit.head = true;
    });
    let fake = FakeHead::default();
    fake.0.lock().unwrap().replies = case.replies.into();
    head_route::install_test_wire(Some(Arc::new(fake.clone())));
    list_capability(case.listed);
    let root = f.ctx.config().project_root.clone().unwrap();
    let (_, arguments) = request_plan("head-escape", "printf head", &root);
    Started {
        f,
        fake,
        worker,
        arguments,
        _guard: WireGuard,
    }
}

impl Started {
    fn run_with(
        &self,
        connection_cancel: Option<PersistentCancelSignal>,
    ) -> (Running, RouteChannel) {
        self.run_with_call(|call| {
            if let Some(signal) = connection_cancel {
                call.connection_cancel = signal;
            }
        })
    }

    fn run_with_call(&self, configure: impl FnOnce(&mut HeldCall)) -> (Running, RouteChannel) {
        let root = self.f.ctx.config().project_root.clone().unwrap();
        let (first, _) = request_plan("head-escape", "printf head", &root);
        let mut call = held_call(&self.f, &self.worker, self.arguments.clone());
        configure(&mut call);
        let route = call.route;
        let running = tokio::spawn(run_with_consent(
            call,
            (first, String::new()),
            |_route, _grants| -> std::future::Ready<Option<(Response, String)>> {
                panic!("AFT must never run a worker's escape on the head's word")
            },
        ));
        (running, route)
    }

    fn run(&self) -> Running {
        self.run_with(None).0
    }

    /// Prefrontal refuses the next `count` requests with `code`.
    fn refuse_admission(&self, code: &str, count: usize) {
        let mut head = self.fake.0.lock().unwrap();
        head.admission_refusals
            .extend(std::iter::repeat_n(code.to_owned(), count));
    }

    /// Hands a request to the head, then drops the connection while it waits.
    async fn leave_with_the_head(&self) {
        let signal = PersistentCancelSignal::new();
        let (running, _) = self.run_with(Some(signal.clone()));
        self.wait_for_method("worker.escape_wait", 1).await;
        signal.cancel();
        assert!(settle(running).await.is_none());
        assert_eq!(saved_asks(self).len(), 1, "the head still has the request");
    }

    /// Runs the call to its reply; a person's card on the way fails the test.
    async fn settle_without_a_card(&self) -> (Response, Option<String>) {
        tokio::select! {
            reply = settle(self.run()) => reply.unwrap(),
            card = wait_for_request(&self.f.fake) => {
                panic!("the head may still run this command; the person was asked too: {card}")
            }
        }
    }

    fn record(&self, call_key: &str) -> records::Record {
        let db = self.f.ctx.db().unwrap();
        let conn = db.lock().unwrap();
        records::get(&conn, call_key).unwrap().unwrap()
    }

    async fn wait_for_method(&self, method: &str, count: usize) {
        tokio::time::timeout(Duration::from_secs(10), async {
            while self.fake.methods().iter().filter(|m| *m == method).count() < count {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the head operation was called");
    }

    /// The person's card is filed unchanged; decline it to end the call.
    async fn decline_card(&self, running: Running) -> Value {
        let card = wait_for_request(&self.f.fake).await;
        assert_eq!(card["kind"], "sandbox_escape");
        assert_eq!(card["sandbox_escape"]["command"], "printf head");
        self.f.fake.answer(
            card["sandbox_escape"]["call_key"].as_str().unwrap(),
            answer(&card, "answered", Some("decline")),
        );
        let (response, _) = settle(running).await.expect("the declined card replies");
        assert_eq!(
            response.data["code"],
            aft_engine::sandbox_spawn::sandbox_escape::DECLINED_CODE
        );
        assert_eq!(
            response.data["message"],
            aft_engine::sandbox_spawn::sandbox_escape::DECLINED
        );
        card
    }
}

async fn settle(running: Running) -> Option<(Response, Option<String>)> {
    tokio::time::timeout(Duration::from_secs(30), running)
        .await
        .expect("the escape call settled")
        .unwrap()
}

/// Approvals takes over the setting while the head still decides.
#[tokio::test]
async fn head_route_forwarded_card_follows_the_setting_at_approvals() {
    let _lock = CONSENT_TEST_LOCK.lock().await;
    for (answers, marked) in [([false, true], true), ([true, false], false)] {
        let s = start(Case {
            replies: vec![Some(json!({"decision": "forward"}))],
            ..Case::default()
        });
        let approvals = super::everyday::Approvals::install(&s.f, marked);
        approvals.next_answers.lock().unwrap().extend(answers);
        let card = s.decline_card(s.run()).await;
        assert!(
            card.get("everyday").is_none(),
            "the older fake never sees it"
        );
        let sent = approvals.sent.lock().unwrap().clone();
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0].get("everyday"), marked.then_some(&json!(true)));
    }
}

fn pending(id: &str) -> Option<Value> {
    Some(json!({"request_id": id, "state": "pending"}))
}

#[tokio::test]
async fn head_route_ran_returns_the_heads_reply_and_files_no_card() {
    let _lock = CONSENT_TEST_LOCK.lock().await;
    let s = start(Case {
        replies: vec![Some(json!({"decision": "ran", "output": "head saw: ok"}))],
        ..Case::default()
    });
    let (response, text) = settle(s.run()).await.unwrap();
    assert!(response.success, "{response:?}");
    assert_eq!(
        text.unwrap(),
        "Your Fonso ran this command in its own shell. Below is your Fonso's reply, not the command's own output:\n\nhead saw: ok"
    );
    assert!(s.f.fake.calls("consent.request").is_empty());

    let calls = s.fake.calls();
    assert_eq!(calls.len(), 1);
    let (route, body) = &calls[0];
    assert_eq!(route.scope, selector(s.worker.scope.as_ref().unwrap()));
    assert_eq!(route.session, s.worker.session);
    assert_eq!(body["method"], "worker.escape_request");
    let params = &body["params"];
    assert_eq!(params["command"], "printf head");
    assert_eq!(params["reason"], "Read this file with the person's login.");
    assert_eq!(params["shell"], "bash");
    assert_eq!(
        params["folder"],
        json!(s.f.ctx.config().project_root.clone().unwrap())
    );
    let row = s.record(params["request_key"].as_str().unwrap());
    assert_eq!(row.decision, "head_ran");
    assert_eq!(row.exit_status, None);
    assert_eq!(row.elicitation_id, None);
}

#[tokio::test]
async fn head_route_declined_reports_the_note_and_runs_nothing() {
    let _lock = CONSENT_TEST_LOCK.lock().await;
    let s = start(Case {
        replies: vec![Some(
            json!({"decision": "declined", "note": "Use the fixture copy instead."}),
        )],
        ..Case::default()
    });
    let (response, text) = settle(s.run()).await.unwrap();
    assert!(!response.success);
    assert_eq!(
        response.data["code"],
        aft_engine::sandbox_spawn::sandbox_escape::DECLINED_CODE
    );
    let text = text.unwrap();
    assert_eq!(
        text,
        "Your Fonso declined to run this command. The command did not run. Your Fonso's note: Use the fixture copy instead."
    );
    assert_eq!(response.data["message"], text);
    assert!(s.f.fake.calls("consent.request").is_empty());
    let key = s.fake.calls()[0].1["params"]["request_key"]
        .as_str()
        .unwrap()
        .to_owned();
    assert_eq!(s.record(&key).decision, "head_declined");
}

#[tokio::test]
async fn head_route_declined_without_a_note_omits_the_note_label() {
    let _lock = CONSENT_TEST_LOCK.lock().await;
    let s = start(Case {
        replies: vec![Some(json!({"decision": "declined"}))],
        ..Case::default()
    });
    let (response, text) = settle(s.run()).await.unwrap();
    let expected = "Your Fonso declined to run this command. The command did not run.";
    assert_eq!(text.as_deref(), Some(expected));
    assert_eq!(response.data["message"], expected);
}

#[tokio::test]
async fn head_route_forward_files_todays_card_with_the_same_key() {
    let _lock = CONSENT_TEST_LOCK.lock().await;
    let s = start(Case {
        replies: vec![Some(json!({"decision": "forward"}))],
        ..Case::default()
    });
    let card = s.decline_card(s.run()).await;
    let key = &s.fake.calls()[0].1["params"]["request_key"];
    assert_eq!(&card["sandbox_escape"]["call_key"], key);
    assert_eq!(s.fake.methods(), ["worker.escape_request"]);
    assert_eq!(s.record(key.as_str().unwrap()).decision, "decline");
}

#[tokio::test]
async fn head_route_retried_person_card_does_not_go_back_to_the_head() {
    let _lock = CONSENT_TEST_LOCK.lock().await;
    let s = start(Case {
        replies: vec![
            Some(json!({"decision": "forward"})),
            Some(json!({"decision": "ran", "output": "should not be asked"})),
        ],
        ..Case::default()
    });
    let signal = PersistentCancelSignal::new();
    let (running, _) = s.run_with(Some(signal.clone()));
    let first = wait_for_request(&s.f.fake).await;
    signal.cancel();
    assert!(settle(running).await.is_none());

    let running = s.run();
    let retry = wait_for_request_at(&s.f.fake, 1).await;
    assert_eq!(retry, first);
    assert_eq!(s.fake.methods(), ["worker.escape_request"]);
    s.f.fake.answer(
        retry["sandbox_escape"]["call_key"].as_str().unwrap(),
        answer(&retry, "answered", Some("decline")),
    );
    let (response, _) = settle(running).await.unwrap();
    assert_eq!(
        response.data["message"],
        aft_engine::sandbox_spawn::sandbox_escape::DECLINED
    );
}

#[tokio::test]
async fn head_route_pending_then_ran_waits_with_the_request_id() {
    let _lock = CONSENT_TEST_LOCK.lock().await;
    let s = start(Case {
        replies: vec![
            pending("wer_1"),
            Some(json!({"state": "pending"})),
            Some(json!({"decision": "ran", "output": "done"})),
        ],
        ..Case::default()
    });
    let (response, text) = settle(s.run()).await.unwrap();
    assert!(response.success, "{response:?}");
    assert!(text.unwrap().ends_with("\n\ndone"));
    assert_eq!(
        s.fake.methods(),
        [
            "worker.escape_request",
            "worker.escape_wait",
            "worker.escape_wait"
        ]
    );
    for (_, wait) in &s.fake.calls()[1..] {
        assert_eq!(wait["params"]["request_id"], "wer_1");
        let budget = wait["params"]["budget_ms"].as_u64().unwrap();
        assert!((1..=100_000).contains(&budget), "{budget}");
    }
    assert!(s.f.fake.calls("consent.request").is_empty());
}

#[tokio::test]
async fn head_route_recovers_when_prefrontal_accepts_but_the_first_reply_is_lost() {
    let _lock = CONSENT_TEST_LOCK.lock().await;
    let s = start(Case {
        replies: vec![
            None,
            pending("wer_lost_reply"),
            Some(json!({"decision": "ran", "output": "recovered answer"})),
        ],
        ..Case::default()
    });
    let running = s.run();
    let (response, text) = tokio::select! {
        reply = settle(running) => reply.unwrap(),
        _ = wait_for_request(&s.f.fake) => panic!("a lost first reply must not file a card"),
    };
    assert!(response.success, "{response:?}");
    assert!(text.unwrap().ends_with("\n\nrecovered answer"));
    assert_eq!(
        s.fake.methods(),
        [
            "worker.escape_request",
            "worker.escape_request",
            "worker.escape_wait"
        ]
    );
    let calls = s.fake.calls();
    assert_eq!(calls[0], calls[1]);
    assert_eq!(calls[2].1["params"]["request_id"], "wer_lost_reply");
    let row = s.record(calls[0].1["params"]["request_key"].as_str().unwrap());
    assert_eq!(row.decision, "head_ran");
    assert_eq!(row.elicitation_id, None);
    assert!(s.f.fake.calls("consent.request").is_empty());
}

#[tokio::test]
async fn head_route_does_not_resend_lost_admission_after_withdrawal() {
    let _lock = CONSENT_TEST_LOCK.lock().await;
    let s = start(Case::default());
    let (key, result) = withdraw_lost_admission(&s).await;
    assert!(result.is_none());
    assert_eq!(s.record(&key).decision, "withdrawn");
    assert!(saved_asks(&s).is_empty());
}

#[tokio::test]
async fn head_route_lost_admission_cancel_preserves_reply_deadline_expiry() {
    let _lock = CONSENT_TEST_LOCK.lock().await;
    let s = start(Case::default());
    let (key, response) = expire_lost_admission(&s).await;
    assert_expired(&s, &key, &response);
    assert!(saved_asks(&s).is_empty());
}

async fn expire_lost_admission(s: &Started) -> (String, Response) {
    let (lose_reply, gate) = tokio::sync::oneshot::channel();
    s.fake.0.lock().unwrap().lose_admission_reply = Some(gate);
    let deadline = Instant::now() + Duration::from_secs(2);
    let (running, _) = s.run_with_call(|call| call.reply_deadline = deadline + RERUN_MARGIN);
    s.wait_for_method("worker.escape_request", 1).await;
    tokio::time::sleep_until(deadline.into()).await;
    lose_reply.send(()).unwrap();

    let (response, _) = settle(running).await.unwrap();
    (cancelled_request_key(s), response)
}

fn assert_expired(s: &Started, key: &str, response: &Response) {
    use aft_engine::sandbox_spawn::sandbox_escape::{EXPIRED, EXPIRED_CODE};

    assert_eq!(
        (&response.data["code"], s.record(key).decision.as_str()),
        (&json!(EXPIRED_CODE), "expired")
    );
    assert_eq!(response.data["message"], EXPIRED);
}

fn saved_asks(s: &Started) -> Vec<asks::AskRecord> {
    let db = s.f.ctx.db().unwrap();
    let conn = db.lock().unwrap();
    asks::for_scope(&conn, &access_grants::scope_key(&s.worker)).unwrap()
}

async fn withdraw_lost_admission(s: &Started) -> (String, Option<(Response, Option<String>)>) {
    let (lose_reply, gate) = tokio::sync::oneshot::channel();
    s.fake.0.lock().unwrap().lose_admission_reply = Some(gate);
    let (running, route) = s.run_with(None);
    s.wait_for_method("worker.escape_request", 1).await;
    aft_subc::testing::consent::note_route_closed(route);
    lose_reply.send(()).unwrap();

    let result = settle(running).await;
    (cancelled_request_key(s), result)
}

fn cancelled_request_key(s: &Started) -> String {
    let calls = s.fake.calls();
    assert_eq!(calls.len(), 2);
    let (request_route, request) = &calls[0];
    assert_eq!(request["method"], "worker.escape_request");
    let key = request["params"]["request_key"].as_str().unwrap();
    assert_eq!(&calls[1].0, request_route);
    assert_eq!(
        calls[1].1,
        json!({"method": "worker.escape_cancel", "params": {"request_key": key}})
    );
    assert!(s.f.fake.calls("consent.request").is_empty());
    key.to_owned()
}

#[tokio::test]
async fn head_route_reports_a_run_that_raced_with_cancel_by_key() {
    let _lock = CONSENT_TEST_LOCK.lock().await;
    let s = start(Case::default());
    s.fake.0.lock().unwrap().cancels.push_back(Some(json!({
        "cancelled": false, "decision": "ran", "output": "finished before cancellation"
    })));
    let (key, result) = withdraw_lost_admission(&s).await;
    let (response, text) = result.unwrap();
    assert!(response.success, "{response:?}");
    assert_eq!(response.data["head_reply"], "finished before cancellation");
    assert!(text.unwrap().ends_with("\n\nfinished before cancellation"));
    assert_eq!(s.record(&key).decision, "head_ran");
    assert!(saved_asks(&s).is_empty());
}

#[tokio::test]
async fn head_route_does_not_file_a_forward_that_raced_with_cancel_by_key() {
    let _lock = CONSENT_TEST_LOCK.lock().await;
    let s = start(Case::default());
    s.fake.0.lock().unwrap().cancels.push_back(Some(json!({
        "cancelled": false, "decision": "forward"
    })));
    let (key, result) = withdraw_lost_admission(&s).await;
    assert!(result.is_none());
    assert_eq!(s.record(&key).decision, "withdrawn");
    assert!(saved_asks(&s).is_empty());
}

#[tokio::test]
async fn head_route_retry_settles_a_tombstoned_key_as_withdrawn() {
    let _lock = CONSENT_TEST_LOCK.lock().await;
    let s = start(Case::default());
    // The cancel reached the head, but AFT never received its confirmation.
    s.fake.0.lock().unwrap().cancels.push_back(None);
    let (key, result) = withdraw_lost_admission(&s).await;
    assert!(result.is_none());
    assert_eq!(saved_asks(&s).len(), 1);

    s.refuse_admission("request_withdrawn", 1);
    let (response, _) = settle(s.run()).await.unwrap();
    assert_eq!(
        response.data["code"],
        aft_engine::sandbox_spawn::sandbox_escape::WITHDRAWN_CODE
    );
    let calls = s.fake.calls();
    assert_eq!(calls.len(), 3);
    assert_eq!(calls[0], calls[2]);
    assert!(s.f.fake.calls("consent.request").is_empty());
    assert_eq!(s.record(&key).decision, "withdrawn");
    assert!(saved_asks(&s).is_empty());
}

#[tokio::test]
async fn head_route_retry_preserves_the_expiry_that_tombstoned_the_key() {
    let _lock = CONSENT_TEST_LOCK.lock().await;
    let s = start(Case::default());
    s.fake.0.lock().unwrap().cancels.push_back(None);
    let (key, response) = expire_lost_admission(&s).await;
    assert_expired(&s, &key, &response);
    assert_eq!(saved_asks(&s).len(), 1);

    // A detached retry can change the history row without changing why the
    // head cancelled the original request.
    let (lose_reply, gate) = tokio::sync::oneshot::channel();
    s.fake.0.lock().unwrap().lose_admission_reply = Some(gate);
    let signal = PersistentCancelSignal::new();
    let (running, _) = s.run_with(Some(signal.clone()));
    s.wait_for_method("worker.escape_request", 2).await;
    signal.cancel();
    lose_reply.send(()).unwrap();
    assert!(settle(running).await.is_none());
    assert_eq!(s.record(&key).decision, "requested");

    s.refuse_admission("request_withdrawn", 1);
    let (response, _) = settle(s.run()).await.unwrap();
    assert_expired(&s, &key, &response);
    let calls = s.fake.calls();
    assert_eq!(calls.len(), 4);
    assert_eq!(calls[0], calls[2]);
    assert_eq!(calls[0], calls[3]);
    assert!(s.f.fake.calls("consent.request").is_empty());
    assert!(saved_asks(&s).is_empty());
}

#[tokio::test]
async fn head_route_exhausted_admission_recovery_keeps_the_request_for_later() {
    let _lock = CONSENT_TEST_LOCK.lock().await;
    let s = start(Case {
        replies: vec![
            Some(json!({"decision": "ran"})),
            None,
            Some(json!({"state": "pending"})),
            Some(json!({"decision": "ran", "output": "recovered later"})),
        ],
        ..Case::default()
    });
    let running = s.run();
    let (response, text) = tokio::select! {
        reply = settle(running) => reply.unwrap(),
        _ = wait_for_request(&s.f.fake) => panic!("uncertain admission must not file a card"),
    };
    let line = "Your Fonso still has this request and may still run the command. Ask again later to get its answer.";
    assert!(!response.success);
    assert_eq!(response.data["message"], line);
    assert_eq!(text.as_deref(), Some(line));
    let calls = s.fake.calls();
    assert_eq!(calls.len(), 3);
    assert_eq!(calls[0].1["method"], "worker.escape_request");
    assert!(calls.iter().all(|call| call == &calls[0]));
    let key = calls[0].1["params"]["request_key"].as_str().unwrap();
    assert_eq!(s.record(key).elicitation_id, None);

    // The person setting applies to new requests only; this one may still
    // belong to the head and must be looked up by the same key.
    s.f.ctx.update_config(|config| {
        config.sandbox.worker_escape_route = Route::Person;
    });
    let (response, text) = settle(s.run()).await.unwrap();
    assert!(response.success, "{response:?}");
    assert!(text.unwrap().ends_with("\n\nrecovered later"));
    assert_eq!(s.fake.calls()[3], calls[0]);
    assert_eq!(s.record(key).decision, "head_ran");
    assert!(s.f.fake.calls("consent.request").is_empty());
}

#[tokio::test]
async fn head_route_cancels_the_request_when_the_call_ends() {
    let _lock = CONSENT_TEST_LOCK.lock().await;
    let s = start(Case {
        replies: vec![pending("wer_2")],
        ..Case::default()
    });
    let (running, route) = s.run_with(None);
    s.wait_for_method("worker.escape_wait", 1).await;
    aft_subc::testing::consent::note_route_closed(route);
    assert!(settle(running).await.is_none());
    assert_eq!(
        s.fake.methods(),
        [
            "worker.escape_request",
            "worker.escape_wait",
            "worker.escape_cancel"
        ]
    );
    assert_eq!(
        s.fake.calls()[2].1,
        json!({"method": "worker.escape_cancel", "params": {"request_id": "wer_2"}})
    );
    assert!(s.f.fake.calls("consent.request").is_empty());
}

#[tokio::test]
async fn head_route_survives_a_restart_by_its_request_key() {
    let _lock = CONSENT_TEST_LOCK.lock().await;
    let s = start(Case {
        replies: vec![pending("esc_restart")],
        ..Case::default()
    });
    // A lost connection keeps the request open at Prefrontal.
    let signal = PersistentCancelSignal::new();
    let (running, _) = s.run_with(Some(signal.clone()));
    s.wait_for_method("worker.escape_wait", 1).await;
    signal.cancel();
    assert!(settle(running).await.is_none());
    assert!(!s
        .fake
        .methods()
        .contains(&"worker.escape_cancel".to_owned()));

    // Reopening the database and binding again must not turn a head request into a card.
    reopen_consent_database(&s.f);
    reattach(&s.f.ctx, &s.worker, &tokio::runtime::Handle::current());
    let row = {
        let db = s.f.ctx.db().unwrap();
        let conn = db.lock().unwrap();
        asks::for_scope(&conn, &access_grants::scope_key(&s.worker))
            .unwrap()
            .pop()
            .expect("the head request survived detaching")
    };
    assert!(
        open_prepared(row).is_none(),
        "a saved head ask is not a card"
    );
    assert!(s.f.fake.calls("consent.request").is_empty());

    // A changed setting applies to new requests, not one the head already owns.
    s.f.ctx.update_config(|config| {
        config.sandbox.worker_escape_route = Route::Person;
    });
    s.fake.0.lock().unwrap().replies = vec![
        pending("esc_restart"),
        Some(json!({"decision": "ran", "output": "after restart"})),
    ]
    .into();
    let (response, text) = settle(s.run()).await.unwrap();
    assert!(response.success, "{response:?}");
    assert!(text.unwrap().ends_with("\n\nafter restart"));
    let requests: Vec<_> = s
        .fake
        .calls()
        .into_iter()
        .filter(|(_, body)| body["method"] == "worker.escape_request")
        .map(|(_, body)| body["params"]["request_key"].clone())
        .collect();
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[0], requests[1]);
    let calls = s.fake.calls();
    assert_eq!(calls[3].1["method"], "worker.escape_wait");
    assert_eq!(calls[3].1["params"]["request_id"], "esc_restart");
    assert_ne!(calls[3].1["params"]["request_id"], requests[0]);
    assert!(s.f.fake.calls("consent.request").is_empty());
}

#[tokio::test]
async fn head_route_refusal_or_lost_wait_falls_back_to_the_card() {
    let _lock = CONSENT_TEST_LOCK.lock().await;
    // A module refusal confirms that Prefrontal did not take the request.
    let s = start(Case::default());
    s.refuse_admission("not_permitted", 1);
    s.decline_card(s.run()).await;
    assert_eq!(s.fake.methods(), ["worker.escape_request"]);
    drop(s);

    // A wait that fails takes the request back before the person is asked.
    let s = start(Case {
        replies: vec![pending("wer_4"), None],
        ..Case::default()
    });
    s.decline_card(s.run()).await;
    assert_eq!(
        s.fake.methods(),
        [
            "worker.escape_request",
            "worker.escape_wait",
            "worker.escape_cancel"
        ]
    );
}

#[tokio::test]
async fn head_route_invalid_params_files_todays_card_without_retrying() {
    let _lock = CONSENT_TEST_LOCK.lock().await;
    let s = start(Case::default());
    s.refuse_admission("invalid_params", 1);
    let card = s.decline_card(s.run()).await;
    assert_eq!(s.fake.methods(), ["worker.escape_request"]);
    assert_eq!(
        card["sandbox_escape"]["call_key"],
        s.fake.calls()[0].1["params"]["request_key"]
    );
}

#[tokio::test]
async fn head_route_unconfirmed_cancel_keeps_the_request_for_retry() {
    let _lock = CONSENT_TEST_LOCK.lock().await;
    for (wait, cancel) in [
        (None, None),
        (None, Some(json!({"cancelled": false}))),
        (Some(json!({"code": "unknown_operation"})), Some(json!({}))),
        (None, Some(json!({"cancelled": false, "decision": "ran"}))),
        (None, Some(json!({"cancelled": "true"}))),
        (
            None,
            Some(json!({"cancelled": true, "decision": "ran", "output": "conflicting"})),
        ),
    ] {
        let s = start(Case {
            replies: vec![pending("wer_5"), wait],
            ..Case::default()
        });
        s.fake.0.lock().unwrap().cancels.push_back(cancel);
        let (response, text) = tokio::select! {
            reply = settle(s.run()) => reply.unwrap(),
            _ = wait_for_request(&s.f.fake) => panic!("a failed cancel must not file a card"),
        };
        let line = "Your Fonso still has this request and may still run the command. Ask again later to get its answer.";
        assert!(!response.success);
        assert_eq!(response.data["message"], line);
        assert_eq!(text.as_deref(), Some(line));
        assert_eq!(
            s.fake.methods(),
            [
                "worker.escape_request",
                "worker.escape_wait",
                "worker.escape_cancel"
            ]
        );

        s.fake.0.lock().unwrap().replies = vec![
            pending("wer_5"),
            Some(json!({"decision": "ran", "output": "recovered answer"})),
        ]
        .into();
        let (response, text) = settle(s.run()).await.unwrap();
        assert!(response.success);
        assert!(text.unwrap().ends_with("\n\nrecovered answer"));
        let calls = s.fake.calls();
        assert_eq!(
            calls[3].1["params"]["request_key"],
            calls[0].1["params"]["request_key"]
        );
        assert_eq!(calls[4].1["params"]["request_id"], "wer_5");
        assert!(s.f.fake.calls("consent.request").is_empty());
    }
}

#[tokio::test]
async fn head_route_uses_an_answer_that_arrived_before_cancel() {
    let _lock = CONSENT_TEST_LOCK.lock().await;
    for (reply, success, decision, suffix) in [
        (
            json!({"cancelled": false, "decision": "ran", "output": "finished before cancellation"}),
            true,
            "head_ran",
            "\n\nfinished before cancellation",
        ),
        (
            json!({"cancelled": false, "decision": "declined", "note": "Not here."}),
            false,
            "head_declined",
            "Your Fonso's note: Not here.",
        ),
    ] {
        let s = start(Case {
            replies: vec![pending("wer_6"), None],
            ..Case::default()
        });
        s.fake.0.lock().unwrap().cancels.push_back(Some(reply));
        let (response, text) = settle(s.run()).await.unwrap();
        assert_eq!(response.success, success);
        assert!(text.unwrap().ends_with(suffix));
        let calls = s.fake.calls();
        assert_eq!(calls[2].1["method"], "worker.escape_cancel");
        let key = calls[0].1["params"]["request_key"].as_str().unwrap();
        assert_eq!(s.record(key).decision, decision);
        assert!(s.f.fake.calls("consent.request").is_empty());
    }

    let s = start(Case {
        replies: vec![pending("wer_7"), None],
        ..Case::default()
    });
    s.fake.0.lock().unwrap().cancels.push_back(Some(json!({
        "cancelled": false, "decision": "forward"
    })));
    let card = s.decline_card(s.run()).await;
    let calls = s.fake.calls();
    assert_eq!(calls[2].1["method"], "worker.escape_cancel");
    assert_eq!(
        card["sandbox_escape"]["call_key"],
        calls[0].1["params"]["request_key"]
    );
}

#[tokio::test]
async fn head_route_is_skipped_unless_chosen_looser_and_listed() {
    let _lock = CONSENT_TEST_LOCK.lock().await;
    let ran = || Some(json!({"decision": "ran", "output": "should not be asked"}));
    for case in [
        // The setting chooses the person.
        Case {
            route: Route::Person,
            replies: vec![ran()],
            ..Case::default()
        },
        // The head runs at the worker's own level.
        Case {
            head: SandboxMode::Strict,
            replies: vec![ran()],
            ..Case::default()
        },
        // Prefrontal does not list the capability.
        Case {
            listed: false,
            replies: vec![ran()],
            ..Case::default()
        },
    ] {
        let s = start(case);
        s.decline_card(s.run()).await;
        assert!(s.fake.calls().is_empty());
    }
}

#[tokio::test]
async fn head_route_project_tier_head_is_dropped_and_files_the_card() {
    let _lock = CONSENT_TEST_LOCK.lock().await;
    let s = start(Case {
        route: Route::Person,
        replies: vec![Some(
            json!({"decision": "ran", "output": "should not be asked"}),
        )],
        ..Case::default()
    });
    let resolved = crate::config_resolve::resolve_config_for_harness(
        &[crate::config_resolve::ConfigTier {
            tier: "project".into(),
            source: s
                .worker
                .project_root
                .join("aft.jsonc")
                .display()
                .to_string(),
            doc: r#"{"sandbox":{"worker_escape_route":"head","profile":{"head":"credentials"}}}"#
                .into(),
        }],
        Some(&crate::harness::Harness::Opencode),
    );
    assert!(resolved
        .dropped
        .iter()
        .any(|drop| drop.key == "sandbox.worker_escape_route"));
    assert_eq!(resolved.config.sandbox.worker_escape_route, Route::Person);
    s.f.ctx
        .update_config(|config| config.sandbox = resolved.config.sandbox);
    s.decline_card(s.run()).await;
    assert!(s.fake.calls().is_empty());
}

#[tokio::test]
async fn head_route_temporary_refusal_on_retry_keeps_the_request_with_the_head() {
    let _lock = CONSENT_TEST_LOCK.lock().await;
    for code in ["internal_error", "module_reloading"] {
        let s = start(Case {
            replies: vec![pending("wer_owned")],
            ..Case::default()
        });
        s.leave_with_the_head().await;

        // One refusal is retried and the head's request is found again.
        s.refuse_admission(code, 1);
        s.fake.0.lock().unwrap().replies = vec![
            pending("wer_owned"),
            Some(json!({"decision": "ran", "output": "found again"})),
        ]
        .into();
        let (response, text) = s.settle_without_a_card().await;
        assert!(response.success, "{code}: {response:?}");
        assert!(text.unwrap().ends_with("\n\nfound again"));
    }
}

#[tokio::test]
async fn head_route_lasting_refusal_on_retry_never_moves_the_request_to_the_person() {
    let _lock = CONSENT_TEST_LOCK.lock().await;
    let s = start(Case {
        replies: vec![pending("wer_owned")],
        ..Case::default()
    });
    s.leave_with_the_head().await;

    s.refuse_admission("internal_error", 3);
    let (response, _) = s.settle_without_a_card().await;
    assert_eq!(response.data["code"], "sandbox_escape_head_pending");
    assert!(
        !s.fake
            .methods()
            .contains(&"worker.escape_cancel".to_owned()),
        "the head may be working on it, so it keeps the request"
    );
    assert_eq!(saved_asks(&s).len(), 1);
}

#[tokio::test]
async fn head_route_first_request_with_a_lasting_error_is_cancelled_then_carded() {
    let _lock = CONSENT_TEST_LOCK.lock().await;
    let s = start(Case::default());
    s.refuse_admission("quota_exhausted", 3);
    let card = s.decline_card(s.run()).await;
    let calls = s.fake.calls();
    assert_eq!(
        s.fake.methods(),
        [
            "worker.escape_request",
            "worker.escape_request",
            "worker.escape_request",
            "worker.escape_cancel"
        ]
    );
    let key = &calls[0].1["params"]["request_key"];
    assert_eq!(calls[3].1["params"], json!({"request_key": key}));
    assert_eq!(&card["sandbox_escape"]["call_key"], key);
}

#[tokio::test]
async fn head_route_first_request_with_a_lasting_error_needs_a_confirmed_cancel() {
    let _lock = CONSENT_TEST_LOCK.lock().await;
    // The cancellation reply is lost, or the head had already run the command.
    let s = start(Case::default());
    s.refuse_admission("internal_error", 3);
    s.fake.0.lock().unwrap().cancels.push_back(None);
    let (response, _) = s.settle_without_a_card().await;
    assert_eq!(response.data["code"], "sandbox_escape_head_pending");
    drop(s);

    let s = start(Case::default());
    s.refuse_admission("internal_error", 3);
    s.fake.0.lock().unwrap().cancels.push_back(Some(json!({
        "cancelled": false, "decision": "ran", "output": "already ran"
    })));
    let (response, _) = s.settle_without_a_card().await;
    assert_eq!(response.data["head_reply"], "already ran");
}

#[tokio::test]
async fn head_route_refusal_of_a_resend_does_not_speak_for_the_first_send() {
    let _lock = CONSENT_TEST_LOCK.lock().await;
    // Prefrontal refuses this send before it looks the key up, so the refusal
    // does not show whether an earlier send reached the head.
    let s = start(Case {
        replies: vec![pending("wer_owned")],
        ..Case::default()
    });
    s.leave_with_the_head().await;
    s.refuse_admission("not_permitted", 1);
    s.fake.0.lock().unwrap().cancels.push_back(None);
    let (response, _) = s.settle_without_a_card().await;
    assert_eq!(response.data["code"], "sandbox_escape_head_pending");

    // Once the cancellation is confirmed the person can be asked.
    s.refuse_admission("not_permitted", 1);
    s.decline_card(s.run()).await;
}

/// Runs a call whose request is taken back from the head, and ends it with
/// `end` before Prefrontal has answered the cancellation.
async fn end_during_cancellation(
    s: &Started,
    configure: impl FnOnce(&mut HeldCall),
    end: impl AsyncFnOnce(RouteChannel),
) -> Option<(Response, Option<String>)> {
    let (release, gate) = tokio::sync::oneshot::channel();
    s.fake.0.lock().unwrap().cancel_gate = Some(gate);
    let (running, route) = s.run_with_call(configure);
    s.wait_for_method("worker.escape_cancel", 1).await;
    end(route).await;
    release.send(()).unwrap();
    let reply = settle(running).await;
    assert!(
        s.f.fake.calls("consent.request").is_empty(),
        "a card was filed for a call that had ended"
    );
    reply
}

fn request_key(s: &Started) -> String {
    let calls = s.fake.calls();
    let key = &calls[0].1["params"]["request_key"];
    key.as_str().unwrap().to_owned()
}

#[tokio::test]
async fn head_route_files_no_card_for_a_call_stopped_during_cancellation() {
    let _lock = CONSENT_TEST_LOCK.lock().await;
    // A refused request is cancelled by key, a lost wait by request id.
    for (refusals, replies) in [(3, vec![]), (0, vec![pending("wer_stopped"), None])] {
        let s = start(Case {
            replies,
            ..Case::default()
        });
        s.refuse_admission("internal_error", refusals);
        let reply = end_during_cancellation(
            &s,
            |_| {},
            async |route| aft_subc::testing::consent::note_route_closed(route),
        )
        .await;
        assert!(reply.is_none());
        assert_eq!(s.record(&request_key(&s)).decision, "withdrawn");
        assert!(saved_asks(&s).is_empty());
    }
}

#[tokio::test]
async fn head_route_files_no_card_after_the_deadline_passed_during_cancellation() {
    let _lock = CONSENT_TEST_LOCK.lock().await;
    let s = start(Case::default());
    s.refuse_admission("internal_error", 3);
    let deadline = Instant::now() + Duration::from_secs(4);
    let (response, _) = end_during_cancellation(
        &s,
        |call| call.reply_deadline = deadline + RERUN_MARGIN,
        async |_| tokio::time::sleep_until(deadline.into()).await,
    )
    .await
    .unwrap();
    assert_expired(&s, &request_key(&s), &response);
    assert!(saved_asks(&s).is_empty());
}

#[tokio::test]
async fn head_route_connection_lost_during_cancellation_leaves_the_card_to_the_retry() {
    let _lock = CONSENT_TEST_LOCK.lock().await;
    let s = start(Case::default());
    s.refuse_admission("internal_error", 3);
    let signal = PersistentCancelSignal::new();
    let cancel = signal.clone();
    let reply = end_during_cancellation(
        &s,
        |call| call.connection_cancel = signal,
        async |_| cancel.cancel(),
    )
    .await;
    assert!(reply.is_none());

    // Prefrontal refuses the cancelled key, so the retry must not send it again.
    let asked = s.fake.calls().len();
    let card = s.decline_card(s.run()).await;
    assert_eq!(s.fake.calls().len(), asked);
    assert_eq!(card["sandbox_escape"]["call_key"], request_key(&s));
}
