use super::*;
use crate::subc::ConsentFuture;
use aft_engine::bash_background::{BgTaskRegistry, HardKill};
use aft_engine::local_secret::program_door::queue::CommandQueue;
use aft_engine::sandbox_spawn::SpawnPlan;
use std::sync::atomic::{AtomicUsize, Ordering};
use tokio::sync::Notify;

const ELICITATION_ID: &str = "el_pending_door";

#[derive(Default)]
struct Transport {
    requested: Notify,
    receipt: Arc<Notify>,
    read: Notify,
    withdrawn: Notify,
    withdrawals: AtomicUsize,
    lose_first_reply: bool,
    payloads: Mutex<Vec<Value>>,
    answer: Option<&'static str>,
    reported: Notify,
    reports: Mutex<Vec<Value>>,
    person_stopped: bool,
}

impl ConsentTransport for Transport {
    fn supports_person_stopped(&self, _: Duration) -> crate::subc::CapabilityFuture {
        let capable = self.person_stopped;
        Box::pin(async move { capable })
    }

    fn call(&self, call: ConsentCall) -> ConsentFuture {
        match call.method {
            "consent.request" => {
                let mut payloads = self.payloads.lock().unwrap();
                payloads.push(call.params);
                let lost = self.lose_first_reply && payloads.len() == 1;
                self.requested.notify_one();
                let receipt = self.receipt.clone();
                Box::pin(async move {
                    if lost {
                        return Err(ConsentError::Unavailable("first receipt lost".into()));
                    }
                    receipt.notified().await;
                    Ok(json!({"elicitation_id": ELICITATION_ID}))
                })
            }
            "consent.await" => {
                assert_eq!(call.params["elicitation_id"], ELICITATION_ID);
                self.read.notify_one();
                if let Some(answer) = self.answer {
                    let mut record = self.payloads.lock().unwrap()[0].clone();
                    record["elicitation_id"] = json!(ELICITATION_ID);
                    record["state"] = json!("answered");
                    record["answered_choice_id"] = json!(answer);
                    record["answered_by"] = json!("user");
                    Box::pin(async move { Ok(record) })
                } else {
                    Box::pin(std::future::pending())
                }
            }
            "consent.withdraw" => {
                let expected = if self.person_stopped {
                    json!({"elicitation_id": ELICITATION_ID, "reason":"person_stopped"})
                } else {
                    json!({"elicitation_id": ELICITATION_ID})
                };
                assert_eq!(call.params, expected);
                self.withdrawals.fetch_add(1, Ordering::SeqCst);
                self.withdrawn.notify_one();
                Box::pin(async { Ok(json!({"state":"withdrawn"})) })
            }
            "consent.report_execution" => {
                self.reports.lock().unwrap().push(call.params);
                self.reported.notify_one();
                Box::pin(async { Ok(json!({})) })
            }
            _ => panic!("unexpected method {}", call.method),
        }
    }
}

#[tokio::test]
async fn program_door_card_reports_a_run_once_answer_dropped_before_handoff() {
    tokio::time::timeout(Duration::from_secs(8), async {
        let registry = BgTaskRegistry::default();
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let id = registry.spawn(
            SpawnPlan::Unsandboxed, "sleep 30", "door-lifetime".into(), root.into(),
            Default::default(), HardKill::After(Duration::from_secs(15)), None,
            root.into(), 1, true, false, Some(root.into()),
        ).unwrap();
        let task = registry.test_task(&id).unwrap();
        let db = Arc::new(aft_db::db::DbMutex::new(aft_db::db::open(&root.join("card.db")).unwrap()));
        let transport = Arc::new(Transport { answer: Some("run_once"), ..Transport::default() });
        let ask = QueuedDoorCards {
            transport: transport.clone(), scope: scope(), project_root: root.into(),
            session: "door-lifetime".into(), db: Arc::downgrade(&db), runtime: tokio::runtime::Handle::current(),
        }.ask();
        let queue = Arc::new(CommandQueue::default());
        let turn = queue.enter().await.unwrap();
        transport.receipt.notify_one();
        let answer = ask(card(root.into()), turn.card(registry.clone(), task, "vercel deploy".into())).await;
        assert!(matches!(&answer, CardAnswer::RunOnce { report: Some(_), .. }));
        assert!(transport.reports.lock().unwrap().is_empty());
        drop(answer);
        transport.reported.notified().await;
        assert_eq!(*transport.reports.lock().unwrap(), [json!({
            "elicitation_id": ELICITATION_ID, "execution": "approved_not_executed", "reason": "refused_at_dispatch"
        })]);
        assert!(!cards::has_pending(&db.lock().unwrap()).unwrap());
        registry.kill(&id, "door-lifetime").unwrap();
    }).await.unwrap();
}

fn scope() -> AuthorizationStamp {
    let stamp = serde_json::from_value::<subc_protocol::scope::ScopeStamp>(json!({
        "owner": {"kind": "reserved", "module_id": "prefrontal-core"},
        "ref": "door-lifetime", "scope_epoch": 1, "kind": "head", "owner_authorized": true
    }))
    .unwrap();
    AuthorizationStamp::from(&stamp)
}

fn card(cwd: PathBuf) -> Card {
    Card {
        command: "vercel deploy".into(),
        cwd,
        shell: "/bin/bash".into(),
        level: crate::config::SandboxMode::Strict,
        background: true,
        reason: String::new(),
        program: "vercel".into(),
        broad: &[],
        pin_changed: false,
        always: None,
        sudo_fingerprint: None,
    }
}

#[tokio::test]
async fn program_door_card_cancellation_withdraws_even_before_the_receipt() {
    for (cancel_during_filing, lose_first_reply, person_stopped) in [
        (false, false, false),
        (true, false, false),
        (false, true, false),
        (false, false, true),
    ] {
        tokio::time::timeout(Duration::from_secs(8), async {
            let registry = BgTaskRegistry::default();
            let dir = tempfile::tempdir().unwrap();
            let root = dir.path();
            let id = registry
                .spawn(
                    SpawnPlan::Unsandboxed,
                    "sleep 30",
                    "door-lifetime".into(),
                    root.into(),
                    Default::default(),
                    HardKill::After(Duration::from_secs(15)),
                    None,
                    root.into(),
                    1,
                    true,
                    false,
                    Some(root.into()),
                )
                .unwrap();
            let task = registry.test_task(&id).unwrap();
            let db = Arc::new(aft_db::db::DbMutex::new(
                aft_db::db::open(&root.join("card.db")).unwrap(),
            ));
            let transport = Arc::new(Transport {
                lose_first_reply,
                person_stopped,
                ..Transport::default()
            });
            let ask = QueuedDoorCards {
                transport: transport.clone(),
                scope: scope(),
                project_root: root.into(),
                session: "door-lifetime".into(),
                db: Arc::downgrade(&db),
                runtime: tokio::runtime::Handle::current(),
            }
            .ask();
            let queue = Arc::new(CommandQueue::default());
            let turn = queue.enter().await.unwrap();
            let waiting = tokio::spawn(ask(
                card(root.into()),
                turn.card(registry.clone(), task, "vercel deploy".into()),
            ));
            transport.requested.notified().await;
            if !cancel_during_filing {
                transport.receipt.notify_one();
                transport.read.notified().await;
                let rows = cards::pending(&db.lock().unwrap()).unwrap();
                assert_eq!(rows.len(), 1);
                assert_eq!(rows[0].elicitation_id, ELICITATION_ID);
                assert!(registry.program_door_wait(&id, "door-lifetime").is_some());
            }
            if person_stopped {
                registry.kill_withdrawn(&id, true).unwrap();
            }
            waiting.abort();
            assert!(waiting.await.err().unwrap().is_cancelled());
            drop(turn);
            if cancel_during_filing {
                transport.receipt.notify_one();
            }
            transport.withdrawn.notified().await;
            let _after_withdrawal = queue.enter().await.unwrap();
            assert!(registry.program_door_wait(&id, "door-lifetime").is_none());
            assert!(!cards::has_pending(&db.lock().unwrap()).unwrap());
            assert_eq!(transport.withdrawals.load(Ordering::SeqCst), 1);
            let payloads = transport.payloads.lock().unwrap();
            assert_eq!(payloads.len(), if lose_first_reply { 2 } else { 1 });
            if lose_first_reply {
                assert_eq!(payloads[0], payloads[1]);
            }
            registry.kill(&id, "door-lifetime").unwrap();
        })
        .await
        .unwrap();
    }
}

#[derive(Default)]
struct Answers(Mutex<std::collections::VecDeque<Result<Value, ConsentError>>>);

impl ConsentTransport for Answers {
    fn call(&self, call: ConsentCall) -> ConsentFuture {
        assert_eq!(call.method, "consent.await");
        let next = self.0.lock().unwrap().pop_front();
        Box::pin(async move { next.expect("the wait went on after its answer") })
    }
}

#[tokio::test(start_paused = true)]
async fn program_door_card_outlives_an_outage_but_not_an_unreadable_answer() {
    let answers = Answers::default();
    let cards = DoorCards {
        transport: &answers,
        scope: scope(),
        project_root: "/work".into(),
        session: "door-lifetime".into(),
    };
    let filed = FiledCard {
        id: ELICITATION_ID.into(),
        fields: cards.prepare(&card("/work".into())).await.unwrap().fields,
    };
    let record = |state: &str| {
        json!({
            "elicitation_id": ELICITATION_ID,
            "kind": "sandbox_escape",
            "state": state,
            "sandbox_escape": filed.fields,
        })
    };
    let outage = || Err(ConsentError::Unavailable("Approvals restarts".into()));
    let give = |replies: Vec<Result<Value, ConsentError>>| {
        answers.0.lock().unwrap().extend(replies);
    };
    let expires = now_ms() + 60_000;

    give(vec![
        outage(),
        outage(),
        Ok(record("pending")),
        outage(),
        Ok(record("expired")),
    ]);
    assert!(matches!(
        wait_for_answer(&cards, &filed, expires).await,
        Ok(CardAnswer::Negative(NegativeAnswer::Expired))
    ));
    assert!(answers.0.lock().unwrap().is_empty());

    give(vec![Ok(json!({"elicitation_id": "el_another_card"}))]);
    assert!(wait_for_answer(&cards, &filed, expires).await.is_err());
}
