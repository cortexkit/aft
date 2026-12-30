use super::*;
use aft_db::local_secret::program_inputs::{self, Owner, PendingStart};
use aft_net::local_secret::statement::program_input::{Cancel, CancelAnswer, Target};
use aft_net::secret::transport::{
    fake::{FakeClaustrum, NONCE},
    SubcSecretUseTransport,
};
use subc_client_rs::ConsumerIdentity;
use subc_protocol::BindIdentity;

struct NoLocalCards;

impl crate::subc::ConsentTransport for NoLocalCards {
    fn call(&self, _: crate::subc::ConsentCall) -> crate::subc::ConsentFuture {
        panic!("the vault's card has no AFT consent-service ID");
    }
}

struct NewStart {
    calls: AtomicUsize,
    db: CardDb,
    old_id: String,
}

impl SecretUseTransport for NewStart {
    fn secret_use(&self, _: Value) -> std::result::Result<Zeroizing<Vec<u8>>, String> {
        panic!("expected a scoped program input request");
    }

    fn secret_local_use(&self, _: &Request) -> std::result::Result<Zeroizing<Vec<u8>>, String> {
        assert!(program_inputs::pending(&self.db.lock().unwrap())
            .unwrap()
            .iter()
            .all(|start| start.start_id != self.old_id));
        self.calls.fetch_add(1, Ordering::SeqCst);
        Ok(Zeroizing::new(br#"{"result":{"status":"released","kind":"agent_api_key","use":"program_input","value":"test-value"}}"#.to_vec()))
    }

    fn secret_cancel(&self, _: &Cancel) -> CancelAnswer {
        panic!("an approved start needs no cancellation");
    }
}

#[tokio::test]
async fn program_input_restart_retries_the_old_route_before_accepting_a_new_start() {
    let _serial = crate::secret::consent::TEST_TRANSPORT_LOCK.lock().unwrap();
    let mut f = fixture();
    let db = f.broker.db.clone();
    let mut old_stamp = context().stamp;
    old_stamp.scope_epoch += 1;
    old_stamp.scope_ref = "previous-scope".into();
    let old_id = "a".repeat(32);
    // A prior broker left the row before its first ask. Model reuse of its
    // PID by giving it a birth identity different from the current process.
    program_inputs::record(
        &db.lock().unwrap(),
        &PendingStart {
            start_id: old_id.clone(),
            stamp: old_stamp.clone(),
            expires_at_ms: now_ms() + 60_000,
            owner: Some(Owner {
                pid: std::process::id(),
                birth: Some("previous-process".into()),
            }),
        },
    )
    .unwrap();

    let daemon = FakeClaustrum::start();
    {
        let mut state = daemon.state.lock().unwrap();
        state.advertises_program_input = true;
        state.open_error = Some(json!({"code":"target_unavailable","message":"vault is starting"}));
    }
    let recovery_transport = Arc::new(SubcSecretUseTransport::for_test(
        daemon.path.clone(),
        BindIdentity::new("aft-secret-use", "program-input-recovery"),
        Duration::from_secs(2),
        ConsumerIdentity {
            module_id: "aft".into(),
            launch_nonce: NONCE.into(),
        },
    ));
    crate::subc::install_secret_transport(Arc::new(NoLocalCards));
    let _runtime = runtime_guard();
    (f.broker.consent, f.broker.lost) = production_consent(&f.broker.context).unwrap();
    let use_transport = Arc::new(NewStart {
        calls: AtomicUsize::new(0),
        db: db.clone(),
        old_id: old_id.clone(),
    });
    f.broker.vault = use_transport.clone();
    let request = Request::program_input(
        &f.broker.context.stamp,
        "backup",
        Target::new(
            "/bin/reader".into(),
            "/bin/reader".into(),
            "a".repeat(64),
            Vec::new(),
            "/work".into(),
            "b".repeat(32),
            None,
        ),
    )
    .unwrap();
    let recover = startup_with_vault(db.clone(), || Some(recovery_transport.clone()));
    let unblock = async {
        loop {
            // Wait until the failed attempt released its claim; the row must
            // still be present, and no new secret.use may have left AFT.
            let attempted = !daemon.state.lock().unwrap().opens.is_empty();
            let rows = program_inputs::pending(&db.lock().unwrap()).unwrap();
            assert_eq!(rows.len(), 1);
            if attempted && rows[0].owner.is_none() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(use_transport.calls.load(Ordering::SeqCst), 0);
        let mut state = daemon.state.lock().unwrap();
        assert!(state.cancels.is_empty());
        state.open_error = None;
    };
    let outcome = tokio::time::timeout(Duration::from_secs(10), async {
        tokio::join!(recover, f.broker.program_input(request), unblock)
    })
    .await;
    crate::secret::consent::install_transport(None);
    let (recovered, approved, ()) = outcome.expect("broker retries recovery and becomes ready");
    recovered.unwrap();
    assert!(approved.is_ok(), "{:?}", approved.err());
    assert_eq!(use_transport.calls.load(Ordering::SeqCst), 1);
    assert!(program_inputs::pending(&db.lock().unwrap())
        .unwrap()
        .is_empty());
    assert_eq!(
        daemon.state.lock().unwrap().cancels,
        [(
            json!(subc_protocol::scope::ScopeSelector::new(
                old_stamp.owner.clone(),
                old_stamp.scope_ref.clone(),
                Some(old_stamp.scope_epoch),
            )),
            json!({"start_id":old_id, "stamp":old_stamp}),
        )]
    );
}
