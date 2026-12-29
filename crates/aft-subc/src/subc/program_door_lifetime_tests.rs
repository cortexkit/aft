use super::*;
use crate::subc::ConsentFuture;
use aft_engine::bash_background::{BgTaskRegistry, HardKill};
use aft_engine::local_secret::program_door::queue::CommandQueue;
use aft_engine::sandbox_spawn::SpawnPlan;
use std::sync::atomic::{AtomicUsize, Ordering};
use tokio::sync::Notify;

#[derive(Default)]
struct Transport {
    requested: Notify,
    receipt: Arc<Notify>,
    read: Notify,
    withdrawn: Notify,
    withdrawals: AtomicUsize,
}

impl ConsentTransport for Transport {
    fn call(&self, call: ConsentCall) -> ConsentFuture {
        match call.method {
            "consent.request" => {
                self.requested.notify_one();
                let receipt = self.receipt.clone();
                Box::pin(async move {
                    receipt.notified().await;
                    Ok(json!({"elicitation_id":"pending-door"}))
                })
            }
            "consent.await" => {
                assert_eq!(call.params["elicitation_id"], "pending-door");
                self.read.notify_one();
                Box::pin(std::future::pending())
            }
            "consent.withdraw" => {
                assert_eq!(call.params["elicitation_id"], "pending-door");
                self.withdrawals.fetch_add(1, Ordering::SeqCst);
                self.withdrawn.notify_one();
                Box::pin(async { Ok(json!({"state":"withdrawn"})) })
            }
            _ => panic!("unexpected method {}", call.method),
        }
    }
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
    }
}

#[tokio::test]
async fn program_door_card_cancellation_withdraws_even_before_the_receipt() {
    for cancel_during_filing in [false, true] {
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
            let transport = Arc::new(Transport::default());
            let ask = QueuedDoorCards {
                transport: transport.clone(),
                scope: scope(),
                project_root: root.into(),
                session: "door-lifetime".into(),
                db: db.clone(),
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
                assert_eq!(rows[0].elicitation_id, "pending-door");
                assert!(registry.program_door_wait(&id, "door-lifetime").is_some());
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
            registry.kill(&id, "door-lifetime").unwrap();
        })
        .await
        .unwrap();
    }
}
