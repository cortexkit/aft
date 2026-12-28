//! A person answers a card in the same moment as AFT takes it back, in both
//! orders. Cingulate settles whichever comes first and replies with that.

use super::*;

type Reply = Result<Value, ConsentError>;

/// Settles a card with `reply` in the moment in which its withdrawal arrives, so
/// the withdrawal comes second.
struct AtWithdrawal {
    fake: Arc<FakeCingulate>,
    reply: Box<dyn Fn() -> Reply + Send + Sync>,
}

impl AtWithdrawal {
    fn settle(&self, id: &str) -> Reply {
        let reply = (self.reply)();
        let mut state = self.fake.state.lock().unwrap();
        state
            .calls
            .push(("consent.withdraw".into(), json!({"elicitation_id": id})));
        if let Ok(record) = &reply {
            state.answers.insert(id.into(), record.clone());
        }
        reply
    }
}

impl ConsentTransport for AtWithdrawal {
    fn call(&self, call: ConsentCall) -> ConsentFuture {
        if call.method != "consent.withdraw" {
            return SharedFake(Arc::clone(&self.fake)).call(call);
        }
        let reply = self.settle(call.params["elicitation_id"].as_str().unwrap());
        Box::pin(async move { reply })
    }

    fn withdraw_idle(&self, id: String, _timeout: Duration) -> ConsentFuture {
        let reply = self.settle(&id);
        Box::pin(async move { reply })
    }
}

fn at_withdrawal(
    f: &Fixture,
    reply: impl Fn() -> Reply + Send + Sync + 'static,
) -> Arc<AtWithdrawal> {
    Arc::new(AtWithdrawal {
        fake: Arc::clone(&f.fake),
        reply: Box::new(reply),
    })
}

const LASTING_ALLOW: &str = "await-settled-reply.json";
const ALLOW_ONCE: &str = "settled-withdraw-reply.json";
const WITHDRAWN: &str = "scope-owner-withdraw-reply.json";

/// A reply that was recorded from Cingulate, with `at` as the time of the answer.
fn recorded(name: &str, at: i64) -> Value {
    let mut record = decode_result(&vector(name)).unwrap();
    record["answered_at_ms"] = json!(at);
    record
}

fn declined(at: i64) -> Value {
    let mut record = recorded(ALLOW_ONCE, at);
    record["outcome"] = json!("deny");
    record["code"] = json!("access_declined");
    record
}

/// Park a call and sweep a day after it, when `reply` settles its card.
/// Returns the time of that sweep.
async fn swept(f: &Fixture, reply: impl Fn(i64) -> Reply + Send + Sync + 'static) -> i64 {
    let time = last_use(f) + IDLE_MS + 1;
    let endpoint = at_withdrawal(f, move || reply(time));
    sweep_at(f, &*endpoint, time).await;
    time
}

async fn sweep_at(f: &Fixture, endpoint: &dyn ConsentTransport, time: i64) {
    let db = f.ctx.db().unwrap();
    observe(&db, time)
        .await
        .run(&db, Some(endpoint), 32, BUDGET, aged_at(time), Instant::now)
        .await
        .unwrap();
}

/// Send the call that `park_call` parked again.
async fn repeat(f: &Fixture, corr: u64) -> Value {
    let arguments = scope_probe_call(f, &f.head_root.join("shared.txt")).arguments;
    receive_tool_reply(
        f.send_tool(&f.worker, "read", arguments, corr, read_dispatch)
            .await,
    )
    .await
}

/// How many different cards were filed.
fn cards(f: &Fixture) -> usize {
    f.fake.state.lock().unwrap().asks.len()
}

fn permitted(f: &Fixture) -> bool {
    let target = f.head_root.join("shared.txt");
    f.worker_grants()
        .iter()
        .any(|grant| grant.covers(AccessOperation::Read, &target))
}

fn left(f: &Fixture) -> bool {
    matches!(f.asks().as_slice(), [ask] if ask.holder.as_deref() == Some(asks::LEFT) && ask.call_key.is_some())
}

#[tokio::test]
async fn consent_answer_race_sweep_saves_a_lasting_allow() {
    let _lock = CONSENT_TEST_LOCK.lock().await;
    let f = fixture(FakeCingulate::up());
    park_call(&f).await;
    swept(&f, |now| Ok(recorded(LASTING_ALLOW, now))).await;
    assert!(permitted(&f), "the allow became a permission");
    assert!(f.asks().is_empty());
    let reply = repeat(&f, 1).await;
    assert!(text(&reply).contains("head-owned contents"), "{reply}");
    assert_eq!(cards(&f), 1, "nothing is asked again");
}

#[tokio::test]
async fn consent_answer_race_sweep_forgets_a_card_that_was_withdrawn_first() {
    let _lock = CONSENT_TEST_LOCK.lock().await;
    for unknown in [
        None,
        Some("elicitation_not_found"),
        Some("elicitation_not_owner"),
    ] {
        let f = fixture(FakeCingulate::up());
        park_call(&f).await;
        swept(&f, move |now| match unknown {
            Some(code) => Err(fake_refusal(code, "no such card")),
            None => Ok(recorded(WITHDRAWN, now)),
        })
        .await;
        assert!(f.asks().is_empty());
        assert!(!permitted(&f));
        set_hold_budget_for_test(Some(Duration::from_millis(100)));
        assert_eq!(code(&repeat(&f, 1).await), "access_pending");
        assert_eq!(cards(&f), 2, "the repeat asks with a new card");
    }
}

#[tokio::test]
async fn consent_answer_race_sweep_leaves_a_single_answer_to_the_repeated_call() {
    let _lock = CONSENT_TEST_LOCK.lock().await;
    for allowed in [true, false] {
        let f = fixture(FakeCingulate::up());
        park_call(&f).await;
        let answered = swept(&f, move |now| {
            Ok(if allowed {
                recorded(ALLOW_ONCE, now)
            } else {
                declined(now)
            })
        })
        .await;
        assert!(left(&f), "{:?}", f.asks());
        assert!(!permitted(&f), "one answer is not a permission");
        sweep_at(&f, &SharedFake(Arc::clone(&f.fake)), answered + IDLE_MS).await;
        assert!(left(&f), "a day after the answer it still counts");

        let reply = repeat(&f, 1).await;
        if allowed {
            assert!(text(&reply).contains("head-owned contents"), "{reply}");
        } else {
            assert_eq!(code(&reply), "access_declined", "{reply}");
        }
        assert_eq!(cards(&f), 1, "nothing is asked again");
        wait_for(|| f.asks().is_empty()).await;
    }
}

#[tokio::test]
async fn consent_answer_race_single_answer_ends_a_day_after_it_was_given() {
    let _lock = CONSENT_TEST_LOCK.lock().await;
    let f = fixture(FakeCingulate::up());
    park_call(&f).await;
    let answered = swept(&f, |now| Ok(recorded(ALLOW_ONCE, now))).await;
    sweep_at(&f, &SharedFake(Arc::clone(&f.fake)), answered + IDLE_MS + 1).await;
    assert!(f.asks().is_empty());
    assert_eq!(f.fake.calls("consent.withdraw").len(), 1);

    // AFT was off when the answer came, and longer than a day.
    let f = fixture(FakeCingulate::up());
    park_call(&f).await;
    swept(&f, |now| Ok(recorded(ALLOW_ONCE, now - IDLE_MS - 1))).await;
    assert!(f.asks().is_empty());
}

#[tokio::test]
async fn consent_answer_race_lasting_allow_waits_until_the_session_binds_again() {
    let _lock = CONSENT_TEST_LOCK.lock().await;
    for bound_before_the_sweep in [true, false] {
        let f = fixture(FakeCingulate::up());
        park_call(&f).await;
        // A new AFT process knows the row, but not yet who asked: the sweep
        // forgets the askers of a database that is closed.
        reopen_consent_database(&f);
        sweep_at(&f, &SharedFake(Arc::clone(&f.fake)), last_use(&f)).await;
        if bound_before_the_sweep {
            answers::remember_open(&f.executor, &f.ctx, &f.worker);
        }
        let scope = access_grants::scope_key(&f.worker);
        let bind = (scope.owner, scope.scope_ref, scope.epoch);
        REATTACHED.lock().unwrap().insert(bind.clone());
        swept(&f, |now| Ok(recorded(LASTING_ALLOW, now))).await;
        if !bound_before_the_sweep {
            assert!(!permitted(&f));
            assert_eq!(f.asks().len(), 1, "the answer waits for its session");
            assert!(!REATTACHED.lock().unwrap().contains(&bind));
            reattach(&f.ctx, &f.worker, &tokio::runtime::Handle::current());
        }
        wait_for(|| permitted(&f) && f.asks().is_empty()).await;
        REATTACHED.lock().unwrap().remove(&bind);
    }
}

#[tokio::test]
async fn consent_answer_race_gives_an_ended_scope_nothing() {
    let _lock = CONSENT_TEST_LOCK.lock().await;
    for answer in [LASTING_ALLOW, ALLOW_ONCE] {
        let f = fixture(FakeCingulate::up());
        park_call(&f).await;
        aft_engine::db::access_grants::end_scope_grants(
            &f.ctx.db().unwrap().lock().unwrap(),
            &access_grants::scope_key(&f.worker),
        )
        .unwrap();
        swept(&f, move |now| Ok(recorded(answer, now))).await;
        assert!(f.asks().is_empty(), "{answer}");
        assert!(f.worker_grants().is_empty(), "{answer}");
    }
}

/// Start the parked call's read, and cancel it while its card is open.
async fn cancelled(f: &Fixture, reply: impl Fn() -> Reply + Send + Sync + 'static) {
    install_test_transport(Some(at_withdrawal(f, reply)));
    set_hold_budget_for_test(Some(Duration::from_secs(60)));
    let arguments = scope_probe_call(f, &f.head_root.join("shared.txt")).arguments;
    let _replies = f
        .send_tool(&f.worker, "read", arguments, 7, read_dispatch)
        .await;
    wait_for(|| f.asks().iter().any(|ask| ask.elicitation_id.is_some())).await;
    assert!(cancel_active_tool_call(&f.active, &f.executor, route_key(41, 1), 7, "test").is_some());
    wait_for(|| f.fake.calls("consent.withdraw").len() == 1).await;
}

#[tokio::test]
async fn consent_answer_race_cancelled_call_keeps_the_answer() {
    let _lock = CONSENT_TEST_LOCK.lock().await;
    let now = aft_engine::db::call_ledger::now_ms();

    let f = fixture(FakeCingulate::up());
    cancelled(&f, move || Ok(recorded(LASTING_ALLOW, now))).await;
    wait_for(|| permitted(&f) && f.asks().is_empty()).await;

    for allowed in [true, false] {
        let f = fixture(FakeCingulate::up());
        cancelled(&f, move || {
            Ok(if allowed {
                recorded(ALLOW_ONCE, now)
            } else {
                declined(now)
            })
        })
        .await;
        wait_for(|| left(&f)).await;
        assert!(!permitted(&f));
        let reply = repeat(&f, 8).await;
        if allowed {
            assert!(text(&reply).contains("head-owned contents"), "{reply}");
        } else {
            assert_eq!(code(&reply), "access_declined", "{reply}");
        }
        assert_eq!(cards(&f), 1, "nothing is asked again");
    }

    let f = fixture(FakeCingulate::up());
    cancelled(&f, move || Ok(recorded(WITHDRAWN, now))).await;
    wait_for(|| f.asks().is_empty()).await;
}

#[tokio::test]
async fn consent_answer_race_cancelled_call_with_a_lost_reply_leaves_the_card_to_the_sweep() {
    let _lock = CONSENT_TEST_LOCK.lock().await;
    let f = fixture(FakeCingulate::up());
    cancelled(&f, || Err(ConsentError::Unavailable("reply lost".into()))).await;
    wait_for(|| {
        !active_tool_call_is_registered(&f.active, route_key(41, 1), 7)
            && LIVE_COVERABLE.lock().unwrap().is_empty()
    })
    .await;
    assert_eq!(f.asks().len(), 1);
    assert!(!left(&f), "nobody knows yet whether it was answered");
    // The cancelled call saves its last use on another thread, and a sweep
    // leaves its card alone until that is done. AFT sweeps every minute, so
    // sweep again here, too.
    let deadline = Instant::now() + Duration::from_secs(30);
    while !permitted(&f) {
        assert!(Instant::now() < deadline, "{:?}", f.asks());
        swept(&f, |now| Ok(recorded(LASTING_ALLOW, now))).await;
    }
}

/// The answer reached the call, which claimed it, and only then the call is
/// cancelled: the answer goes back to its card.
#[tokio::test]
async fn consent_answer_race_cancelled_call_gives_back_an_answer_it_claimed() {
    let _lock = CONSENT_TEST_LOCK.lock().await;
    let f = fixture(FakeCingulate::up());
    set_hold_budget_for_test(Some(Duration::from_secs(60)));
    let gate = FinishGateOverride::install("subc-41-7", true);
    let arguments = scope_probe_call(&f, &f.head_root.join("shared.txt")).arguments;
    let _replies = f
        .send_tool(&f.worker, "read", arguments, 7, read_dispatch)
        .await;
    wait_for(|| !f.fake.calls("consent.request").is_empty()).await;
    let call_key = f.fake.calls("consent.request")[0]["call_key"].clone();
    f.fake.answer(
        call_key.as_str().unwrap(),
        recorded(ALLOW_ONCE, aft_engine::db::call_ledger::now_ms()),
    );
    wait_for(|| gate.0.entered.load(Ordering::SeqCst)).await;
    assert_eq!(f.asks()[0].call_key, None, "the answer is claimed");
    assert!(cancel_active_tool_call(&f.active, &f.executor, route_key(41, 1), 7, "test").is_some());
    wait_for(|| f.fake.calls("consent.withdraw").len() == 1).await;
    gate.release();
    wait_for(|| left(&f)).await;
    drop(gate);
    let reply = repeat(&f, 8).await;
    assert!(text(&reply).contains("head-owned contents"), "{reply}");
    assert_eq!(cards(&f), 1, "nothing is asked again");
}

/// Nothing holds this call as active, so its first look at the card finds it cancelled.
async fn hold_shell(f: &Fixture) -> Hold {
    let mut call = scope_probe_call(f, &f.head_root);
    call.reply_deadline = Instant::now() + Duration::from_secs(60);
    let owner = SettlementOwner::new(&call);
    hold(
        &call,
        Permission::Shell {
            command: "ls".into(),
            cwd: f.head_root.clone(),
            permissions: vec!["ls".into()],
        },
        Instant::now() + Duration::from_secs(30),
        &RouteHold::new(call.route),
        None,
        &owner.0,
    )
    .await
}

#[tokio::test]
async fn consent_answer_race_cancelled_shell_command_keeps_its_approval_for_a_day() {
    let _lock = CONSENT_TEST_LOCK.lock().await;
    let now = aft_engine::db::call_ledger::now_ms();
    for repeated in [true, false] {
        let f = fixture(FakeCingulate::up());
        install_test_transport(Some(at_withdrawal(&f, move || {
            // For a command, "for this task" also counts once.
            Ok(recorded(LASTING_ALLOW, now))
        })));
        assert!(matches!(hold_shell(&f).await, Hold::Abandoned));
        assert!(left(&f), "{:?}", f.asks());
        assert!(f.worker_grants().is_empty());
        if repeated {
            let Hold::Run { once, .. } = hold_shell(&f).await else {
                panic!("the repeat uses the answer")
            };
            assert!(matches!(once.as_slice(), [Permission::Shell { .. }]));
            assert_eq!(cards(&f), 1);
        } else {
            let endpoint = SharedFake(Arc::clone(&f.fake));
            sweep_at(&f, &endpoint, now + IDLE_MS).await;
            assert!(left(&f));
            sweep_at(&f, &endpoint, now + IDLE_MS + 1).await;
            assert!(f.asks().is_empty());
            assert_eq!(f.fake.calls("consent.withdraw").len(), 1);
        }
    }
}

/// Cingulate starts with an empty database, `times` in a row, while a call waits.
struct EmptiedDatabase {
    fake: Arc<FakeCingulate>,
    code: &'static str,
    times: AtomicU64,
}

impl ConsentTransport for EmptiedDatabase {
    fn call(&self, call: ConsentCall) -> ConsentFuture {
        #[allow(deprecated)] // try_update from Rust 1.99; the MSRV (1.92) lacks it
        let empties = call.method == "consent.await"
            && self
                .times
                .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |left| {
                    left.checked_sub(1)
                })
                .is_ok();
        if empties {
            self.fake.state.lock().unwrap().asks.clear();
            let refusal = fake_refusal(self.code, "no such card");
            return Box::pin(async move { Err(refusal) });
        }
        SharedFake(Arc::clone(&self.fake)).call(call)
    }
}

fn emptied_database(f: &Fixture, code: &'static str, times: u64) {
    install_test_transport(Some(Arc::new(EmptiedDatabase {
        fake: Arc::clone(&f.fake),
        code,
        times: AtomicU64::new(times),
    })));
}

#[tokio::test]
async fn consent_unknown_card_is_filed_once_more_for_a_waiting_call() {
    let _lock = CONSENT_TEST_LOCK.lock().await;
    for code in ["elicitation_not_found", "elicitation_not_owner"] {
        let f = fixture(FakeCingulate::up());
        set_hold_budget_for_test(Some(Duration::from_secs(60)));
        emptied_database(&f, code, 1);
        let replies = f
            .send_read(&f.worker, &f.head_root.join("shared.txt"), 7)
            .await;
        wait_for(|| f.fake.calls("consent.request").len() == 2).await;
        let call_key = f.fake.calls("consent.request")[1]["call_key"].clone();
        f.fake.answer(
            call_key.as_str().unwrap(),
            json!({"state":"settled", "outcome":"allow_once", "answered_by":"user"}),
        );
        let reply = receive_tool_reply(replies).await;
        assert!(text(&reply).contains("head-owned contents"), "{reply}");
        assert_eq!(f.fake.calls("consent.request").len(), 2);
    }
}

#[tokio::test]
async fn consent_unknown_card_is_not_filed_a_third_time() {
    let _lock = CONSENT_TEST_LOCK.lock().await;
    let f = fixture(FakeCingulate::up());
    set_hold_budget_for_test(Some(Duration::from_secs(60)));
    emptied_database(&f, "elicitation_not_found", 9);
    let reply = f.read(&f.worker, &f.head_root.join("shared.txt"), 7).await;
    assert_eq!(
        super::super::code(&reply),
        "elicitation_not_found",
        "{reply}"
    );
    assert_eq!(f.fake.calls("consent.request").len(), 2);
    assert!(f.asks().is_empty());
}

#[tokio::test]
async fn consent_unknown_card_of_a_shell_command_is_asked_again() {
    let _lock = CONSENT_TEST_LOCK.lock().await;
    let f = fixture(FakeCingulate::up());
    emptied_database(&f, "elicitation_not_found", 1);
    let held = hold_shell(&f).await;
    assert!(matches!(
        held,
        Hold::Lost {
            grant: Permission::Shell { .. },
            ..
        }
    ));
    assert_eq!(
        f.asks().len(),
        1,
        "the ask is still there to be filed again"
    );
}
