//! Close an escape card when its original command did not return after restart.
use super::*;
use crate::db::call_ledger::approval_cards;
use crate::subc::consent::{card_unknown, sandbox_escape};

const RESTART_GRACE: Duration = Duration::from_secs(120);

pub(super) struct Sweep {
    started_ms: i64,
    cursor: i64,
    ended_cursor: i64,
}

impl Sweep {
    pub(super) fn new(started_ms: i64) -> Self {
        Self {
            started_ms,
            cursor: 0,
            ended_cursor: 0,
        }
    }

    pub(super) async fn run(
        &mut self,
        db: &Db,
        transport: Option<&dyn ConsentTransport>,
        awake: Duration,
    ) -> Result<(), String> {
        let Some(transport) = transport else {
            return Ok(());
        };
        self.pass(db, transport, true).await?;
        if awake >= RESTART_GRACE {
            self.pass(db, transport, false).await?;
        }
        Ok(())
    }

    async fn pass(
        &mut self,
        db: &Db,
        transport: &dyn ConsentTransport,
        ended_only: bool,
    ) -> Result<(), String> {
        let deadline = Instant::now() + SWEEP_BUDGET;
        let next = if ended_only {
            &mut self.ended_cursor
        } else {
            &mut self.cursor
        };
        let cursor = *next;
        let started_ms = self.started_ms;
        let rows = blocking(db, move |conn| {
            candidates(conn, cursor, ROW_LIMIT, Some(started_ms), ended_only)
        })
        .await?;
        let end = (rows.len() as i64) < ROW_LIMIT;
        for row in rows {
            if Instant::now() >= deadline {
                if ended_only && *next != cursor {
                    approval_cards::WAKE.notify_one();
                }
                return Ok(());
            }
            *next = row.rowid;
            // A retry must take the same lease before reading the ask. Never
            // hold aft.db while talking to Cingulate.
            let Some(_guard) = begin_withdrawal(&row.key) else {
                continue;
            };
            let candidate = row.clone();
            let Some(ask) = blocking(db, move |conn| {
                if !candidate.still_current(conn)?
                    || approval_cards::ended_call(conn, &candidate.key)? != candidate.ended_call
                {
                    return Ok(None);
                }
                let person_stopped = approval_cards::person_stopped(conn, &candidate.key)?;
                Ok(asks::get(conn, &candidate.key)?
                    .filter(|ask| {
                        ask.pending.as_ref().is_some_and(sandbox_escape::is_escape)
                            && !ask.holder_is_live()
                    })
                    .map(|ask| (ask, person_stopped)))
            })
            .await?
            else {
                continue;
            };
            let timeout = deadline
                .saturating_duration_since(Instant::now())
                .min(super::super::UNARY_TIMEOUT);
            if timeout.is_zero() {
                return Ok(());
            }
            withdraw(db, transport, ask.0, ask.1, timeout).await?;
        }
        if end {
            *next = 0;
        } else if ended_only {
            approval_cards::WAKE.notify_one();
        }
        Ok(())
    }
}

// The caller holds the ask lease through the check, withdrawal and deletion.
async fn withdraw(
    db: &Db,
    transport: &dyn ConsentTransport,
    ask: asks::AskRecord,
    person_stopped: bool,
    timeout: Duration,
) -> Result<bool, String> {
    let (Some(id), Some(card_key)) = (ask.elicitation_id.clone(), ask.call_key.clone()) else {
        return Ok(false);
    };
    let request = if person_stopped {
        transport.withdraw_idle_person_stopped(id, timeout)
    } else {
        transport.withdraw_idle(id, timeout)
    };
    let record = match tokio::time::timeout(timeout, request).await {
        Ok(Ok(record)) if matches!(sandbox_escape::decode_record(&record), Ok(settled) if settled != super::super::Settlement::Pending) => {
            Some(record)
        }
        Ok(Err(ConsentError::Refused { code, .. })) if card_unknown(&code) => None,
        // A later pass retries the same id after an uncertain withdrawal.
        _ => return Ok(false),
    };
    blocking(db, move |conn| {
        let tx = conn.unchecked_transaction()?;
        let Some(current) = asks::get(&tx, &ask.key)?.filter(|current| {
            current.call_key == ask.call_key && current.elicitation_id == ask.elicitation_id
        }) else {
            return Ok(true);
        };
        #[cfg(unix)]
        if let Some(record) = record {
            sandbox_escape::save_recovered(&tx, &current, &record)?;
        }
        #[cfg(not(unix))]
        let _ = record;
        let ended = approval_cards::ended_call(&tx, &current.key)?;
        discard_card(&tx, &current.key, &card_key)?;
        tx.commit()?;
        if let Some(call_key) = ended {
            tracing::info!(call_key = %call_key, "closed approval card for a call that did not start");
        }
        Ok(true)
    })
    .await
}

pub(in crate::subc::consent) async fn attach_escape_retry(
    call: &HeldCall,
    key: &AskKey,
) -> Result<(), String> {
    let db = call
        .executor
        .actor_context(&call.identity.root)
        .and_then(|ctx| ctx.db());
    let Some(db) = db else { return Ok(()) };
    let key = key.clone();
    let ledger_key = call.ledger_key.clone();
    let Some(ask) = blocking(&db, move |conn| {
        // A retry can take over the card only if its earlier outcome has not
        // been returned. The outcome read and this handover share the DB lock.
        let tx =
            rusqlite::Transaction::new_unchecked(conn, rusqlite::TransactionBehavior::Immediate)?;
        let ended = if approval_cards::ended_call(&tx, &key)?.is_some() {
            let person_stopped = approval_cards::person_stopped(&tx, &key)?;
            asks::get(&tx, &key)?.map(|ask| (ask, person_stopped))
        } else {
            approval_cards::attach(&tx, &key, ledger_key.as_ref())?;
            None
        };
        tx.commit()?;
        Ok(ended)
    })
    .await?
    else {
        return Ok(());
    };
    if let Some(transport) = sandbox_escape::card_transport() {
        if withdraw(
            &db,
            transport.as_ref(),
            ask.0,
            ask.1,
            super::super::UNARY_TIMEOUT,
        )
        .await?
        {
            return Ok(());
        }
    }
    Err("the earlier approval card could not be withdrawn yet".into())
}

pub(in crate::subc::consent) async fn link_escape_card(
    call: &HeldCall,
    key: &AskKey,
) -> Result<(), String> {
    let Some(ledger_key) = call.ledger_key.clone() else {
        return Ok(());
    };
    let key = key.clone();
    super::super::with_db(call, move |conn, _| {
        approval_cards::attach(conn, &key, Some(&ledger_key))
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::access_asks::Permission;
    use crate::db::call_ledger as ledger;
    use crate::subc::{ConsentCall, ConsentFuture};
    use serde_json::Value;

    struct Approvals {
        db: Db,
        attempts: Mutex<Vec<String>>,
        replies: HashMap<String, Value>,
        down: std::sync::atomic::AtomicBool,
        pause: Option<Arc<(tokio::sync::Notify, tokio::sync::Notify)>>,
    }

    impl ConsentTransport for Approvals {
        fn call(&self, _: ConsentCall) -> ConsentFuture {
            panic!("recovery must not file or await cards")
        }

        fn withdraw_idle(&self, id: String, _: Duration) -> ConsentFuture {
            assert!(
                self.db.try_lock().is_ok(),
                "withdrawal held the database lock"
            );
            self.attempts.lock().unwrap().push(id.clone());
            let reply = if self.down.load(std::sync::atomic::Ordering::SeqCst) {
                Err(ConsentError::Unavailable("restarting".into()))
            } else {
                Ok(self.replies[&id].clone())
            };
            let pause = self.pause.clone();
            Box::pin(async move {
                if let Some(pause) = pause {
                    pause.0.notify_one();
                    pause.1.notified().await;
                }
                reply
            })
        }

        fn withdraw_idle_person_stopped(&self, id: String, timeout: Duration) -> ConsentFuture {
            self.attempts
                .lock()
                .unwrap()
                .push(format!("person_stopped:{id}"));
            self.withdraw_idle(id, timeout)
        }
    }

    fn key(name: &str) -> AskKey {
        AskKey {
            scope: ScopeKey {
                owner: "owner".into(),
                scope_ref: "worker".into(),
                epoch: 1,
            },
            args_hash: name.into(),
        }
    }

    fn seed(db: &Db, name: &str, request: &Value, permission: &Permission) {
        let conn = db.lock().unwrap();
        let key = key(name);
        let scope = subc_protocol::scope::ScopeSelector::new(
            subc_protocol::Principal::Direct,
            "worker",
            Some(1),
        );
        asks::open_permission(&conn, &key, name, &json!(scope), request, permission, 1).unwrap();
        asks::set_elicitation(&conn, &key, name, &format!("el_{name}")).unwrap();
    }

    fn escape() -> Permission {
        Permission::SandboxEscape {
            command: "/bin/pwd".into(),
            cwd: if cfg!(windows) {
                r"C:\project"
            } else {
                "/project"
            }
            .into(),
            permissions: vec!["esc_before_restart".into()],
            shell: if cfg!(windows) {
                r"C:\Windows\System32\cmd.exe"
            } else {
                "/bin/sh"
            }
            .into(),
            escapes_level: "strict".into(),
            background: false,
            reason: "Check the working folder.".into(),
            partly_read: false,
        }
    }

    fn record(name: &str, state: &str) -> Value {
        let request = sandbox_escape::request_params(name, &escape());
        json!({
            "elicitation_id": format!("el_{name}"),
            "kind": "sandbox_escape",
            "state": state,
            "sandbox_escape": request["sandbox_escape"],
        })
    }

    fn admit(conn: &Connection, name: &str) -> ledger::Key {
        let provider_key = ledger::Key {
            carrier: "reserved:runner".into(),
            call_key: format!("tool-{name}"),
        };
        let scope = ledger::ScopeIdentity {
            owner: "reserved:runner".into(),
            scope_ref: "worker".into(),
            scope_epoch: 1,
        };
        ledger::admit(
            conn,
            &provider_key,
            name,
            Some(&scope),
            ledger::State::Prepared,
        )
        .unwrap();
        provider_key
    }

    fn read_outcome(conn: &Connection, limit: u32) -> Value {
        let body = ledger::late_results(
            conn,
            "reserved:runner",
            "restarted",
            None,
            Some(limit),
            wall_now(),
            usize::MAX,
        )
        .unwrap()
        .unwrap();
        serde_json::from_slice(&body).unwrap()
    }

    #[tokio::test]
    async fn consent_person_stop_survives_restart_before_approvals_answers() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("aft.db");
        let db = Arc::new(DbMutex::new(crate::db::open(&db_path).unwrap()));
        seed(&db, "person", &json!({}), &escape());
        {
            let conn = db.lock().unwrap();
            let provider_key = admit(&conn, "person");
            let scope = ledger::get(&conn, &provider_key).unwrap().unwrap().scope;
            approval_cards::attach(&conn, &key("person"), Some(&provider_key)).unwrap();
            let (withdrawn, _) = ledger::withdraw_with_waiter(
                &conn,
                &provider_key,
                scope.as_ref(),
                wall_now(),
                usize::MAX,
                None,
                true,
            )
            .unwrap();
            assert!(matches!(
                withdrawn,
                ledger::Withdrawal::Answer {
                    held_withdrawn: true,
                    ..
                }
            ));
        }
        drop(db);

        let db = Arc::new(DbMutex::new(crate::db::open(&db_path).unwrap()));
        ledger::recover(&db.lock().unwrap()).unwrap();
        let approvals = Approvals {
            db: db.clone(),
            attempts: Mutex::default(),
            replies: HashMap::from([("el_person".into(), record("person", "withdrawn"))]),
            down: false.into(),
            pause: None,
        };
        Sweep::new(2)
            .run(&db, Some(&approvals), Duration::ZERO)
            .await
            .unwrap();
        assert_eq!(
            *approvals.attempts.lock().unwrap(),
            ["person_stopped:el_person", "el_person"]
        );
        assert!(asks::get(&db.lock().unwrap(), &key("person"))
            .unwrap()
            .is_none());
    }

    #[tokio::test]
    async fn consent_restart_reported_outcome_withdraws_before_grace_and_retries() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("aft.db");
        let db = Arc::new(DbMutex::new(crate::db::open(&db_path).unwrap()));
        seed(&db, "ended", &json!({}), &escape());
        seed(&db, "unreported", &json!({}), &escape());
        let provider_key = {
            let conn = db.lock().unwrap();
            let provider_key = admit(&conn, "ended");
            approval_cards::attach(&conn, &key("ended"), Some(&provider_key)).unwrap();
            assert!(asks::refresh_pending(&conn, &key("ended"), "ended", &escape()).unwrap());
            let raw: String = conn
                .query_row(
                    "SELECT pending FROM access_asks WHERE call_key='ended'",
                    [],
                    |row| row.get(0),
                )
                .unwrap();
            let linked: Value = serde_json::from_str(&raw).unwrap();
            assert!(linked["_aft_ledger"].is_object());
            let decoded: Permission = serde_json::from_value(linked).unwrap();
            assert_eq!(decoded, escape());
            provider_key
        };
        drop(db);
        let db = Arc::new(DbMutex::new(crate::db::open(&db_path).unwrap()));
        ledger::recover(&db.lock().unwrap()).unwrap();
        {
            let conn = db.lock().unwrap();
            let other = admit(&conn, "unreported");
            approval_cards::attach(&conn, &key("unreported"), Some(&other)).unwrap();
            ledger::recover(&conn).unwrap();
        }

        let mut answer = record("ended", "answered");
        answer["answered_by"] = json!("user");
        answer["answered_choice_id"] = json!("run_once");
        let approvals = Approvals {
            db: db.clone(),
            attempts: Mutex::default(),
            replies: HashMap::from([("el_ended".into(), answer)]),
            down: true.into(),
            pause: None,
        };
        let mut sweep = Sweep::new(2);
        sweep
            .run(&db, Some(&approvals), Duration::ZERO)
            .await
            .unwrap();
        assert!(approvals.attempts.lock().unwrap().is_empty());

        {
            let conn = db.lock().unwrap();
            // Read only the first outcome. Keep the second card available for
            // a retry even though its call also settled on recovery.
            let first = read_outcome(&conn, 1);
            let name = first["entries"][0]["call_key"].as_str().unwrap();
            assert_eq!(name, provider_key.call_key);
            assert_eq!(first["entries"][0]["reason"], "restart_before_dispatch");
        }
        sweep
            .run(&db, Some(&approvals), Duration::ZERO)
            .await
            .unwrap();
        assert!(asks::get(&db.lock().unwrap(), &key("ended"))
            .unwrap()
            .is_some());

        approvals
            .down
            .store(false, std::sync::atomic::Ordering::SeqCst);
        sweep
            .run(&db, Some(&approvals), SWEEP_PERIOD)
            .await
            .unwrap();
        sweep
            .run(&db, Some(&approvals), SWEEP_PERIOD)
            .await
            .unwrap();
        assert_eq!(
            *approvals.attempts.lock().unwrap(),
            ["el_ended", "el_ended"]
        );
        let conn = db.lock().unwrap();
        assert!(asks::get(&conn, &key("ended")).unwrap().is_none());
        assert!(asks::get(&conn, &key("unreported")).unwrap().is_some());
        assert!(!ledger::begin_approved(&conn, &provider_key).unwrap());
        drop(conn);

        let _retry = watch(key("unreported")).await;
        {
            let conn = db.lock().unwrap();
            let retry = admit(&conn, "retry");
            approval_cards::attach(&conn, &key("unreported"), Some(&retry)).unwrap();
            assert_eq!(
                read_outcome(&conn, 2)["entries"][1]["call_key"],
                "tool-unreported"
            );
        }
        drop(_retry);
        sweep
            .run(&db, Some(&approvals), SWEEP_PERIOD)
            .await
            .unwrap();
        assert!(asks::get(&db.lock().unwrap(), &key("unreported"))
            .unwrap()
            .is_some());
    }

    #[tokio::test]
    async fn consent_restart_retry_waits_for_withdrawal_lease_before_refiling() {
        let dir = tempfile::tempdir().unwrap();
        let db = Arc::new(DbMutex::new(
            crate::db::open(&dir.path().join("aft.db")).unwrap(),
        ));
        seed(&db, "racing", &json!({}), &escape());
        {
            let conn = db.lock().unwrap();
            let provider_key = admit(&conn, "racing");
            approval_cards::attach(&conn, &key("racing"), Some(&provider_key)).unwrap();
            ledger::recover(&conn).unwrap();
            assert_eq!(
                read_outcome(&conn, 1)["entries"][0]["call_key"],
                provider_key.call_key
            );
        }

        let pause = Arc::new((tokio::sync::Notify::new(), tokio::sync::Notify::new()));
        let approvals = Approvals {
            db: db.clone(),
            attempts: Mutex::default(),
            replies: HashMap::from([("el_racing".into(), record("racing", "withdrawn"))]),
            down: false.into(),
            pause: Some(pause.clone()),
        };
        let sweep_db = db.clone();
        let sweeping = tokio::spawn(async move {
            Sweep::new(2)
                .run(&sweep_db, Some(&approvals), Duration::ZERO)
                .await
                .unwrap();
        });
        tokio::time::timeout(SWEEP_BUDGET, pause.0.notified())
            .await
            .unwrap();
        let retry = watch(key("racing"));
        tokio::pin!(retry);
        // Poll while Approvals has not answered; the retry cannot read the row yet.
        assert!(futures_util::poll!(&mut retry).is_pending());
        pause.1.notify_one();
        let _retry_lease = retry.await;
        sweeping.await.unwrap();
        assert!(asks::get(&db.lock().unwrap(), &key("racing"))
            .unwrap()
            .is_none());
    }

    #[tokio::test]
    async fn consent_restart_sweeps_only_orphaned_escape_after_grace() {
        let dir = tempfile::tempdir().unwrap();
        let db = Arc::new(DbMutex::new(
            crate::db::open(&dir.path().join("aft.db")).unwrap(),
        ));
        seed(&db, "orphan", &json!({}), &escape());
        seed(&db, "resumed", &json!({}), &escape());
        seed(
            &db,
            "shell",
            &json!({}),
            &Permission::Shell {
                command: "pwd".into(),
                cwd: "/project".into(),
                permissions: Vec::new(),
            },
        );
        seed(
            &db,
            "file",
            &json!({}),
            &Permission::File(crate::access_policy::AccessGrant {
                path: "/project/file".into(),
                kind: crate::access_policy::GrantKind::File,
                operation: crate::access_policy::AccessOperation::Read,
            }),
        );
        let _resumed = watch(key("resumed")).await;
        let approvals = Approvals {
            db: db.clone(),
            attempts: Mutex::default(),
            replies: HashMap::from([("el_orphan".into(), record("orphan", "withdrawn"))]),
            down: true.into(),
            pause: None,
        };
        let mut sweep = Sweep::new(2);
        sweep
            .run(
                &db,
                Some(&approvals),
                RESTART_GRACE - Duration::from_secs(1),
            )
            .await
            .unwrap();
        assert!(approvals.attempts.lock().unwrap().is_empty());
        sweep
            .run(&db, Some(&approvals), RESTART_GRACE)
            .await
            .unwrap();
        assert!(asks::get(&db.lock().unwrap(), &key("orphan"))
            .unwrap()
            .is_some());

        approvals
            .down
            .store(false, std::sync::atomic::Ordering::SeqCst);
        for step in [1, 2] {
            sweep
                .run(&db, Some(&approvals), RESTART_GRACE + SWEEP_PERIOD * step)
                .await
                .unwrap();
        }
        assert_eq!(
            *approvals.attempts.lock().unwrap(),
            ["el_orphan", "el_orphan"]
        );
        let conn = db.lock().unwrap();
        assert!(asks::get(&conn, &key("orphan")).unwrap().is_none());
        for name in ["resumed", "shell", "file"] {
            assert!(asks::get(&conn, &key(name)).unwrap().is_some(), "{name}");
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn consent_restart_saves_only_a_bound_lasting_answer() {
        let dir = tempfile::tempdir().unwrap();
        let db = Arc::new(DbMutex::new(
            crate::db::open(&dir.path().join("aft.db")).unwrap(),
        ));
        let mut replies = HashMap::new();
        for name in [
            "always",
            "once",
            "legacy",
            "wrong_id",
            "wrong_call",
            "no_presence",
        ] {
            let mut request = sandbox_escape::request_params(name, &escape());
            request["require_presence"] = json!(true);
            request["_live_escape_only"] = if name == "legacy" {
                json!(true)
            } else {
                json!({"member": {"project_root": "/project", "programs": ["/bin/pwd"],
                    "worktrees": ["/worktree"]}, "worker": true, "agent_id": "agent"})
            };
            seed(&db, name, &request, &escape());
            let mut reply = record(name, "answered");
            reply["answered_by"] = json!("user");
            reply["presence"] = json!(if name == "no_presence" {
                "missing"
            } else {
                "verified"
            });
            reply["answered_choice_id"] = json!(if name == "once" {
                "run_once"
            } else {
                "always_programs"
            });
            if name != "once" {
                reply["include_worktrees"] = json!(true);
            }
            if name == "wrong_id" {
                reply["elicitation_id"] = json!("el_other");
            }
            if name == "wrong_call" {
                reply["sandbox_escape"]["call_key"] = json!("other");
            }
            replies.insert(format!("el_{name}"), reply);
        }
        let approvals = Approvals {
            db: db.clone(),
            attempts: Mutex::default(),
            replies,
            down: false.into(),
            pause: None,
        };
        let mut sweep = Sweep::new(2);
        for step in [0, 1] {
            sweep
                .run(&db, Some(&approvals), RESTART_GRACE + SWEEP_PERIOD * step)
                .await
                .unwrap();
        }
        assert_eq!(approvals.attempts.lock().unwrap().len(), 6);
        let conn = db.lock().unwrap();
        let grants = crate::db::program_grants::list(&conn, None).unwrap();
        let [grant] = grants.as_slice() else {
            panic!("expected one grant: {grants:?}")
        };
        assert_eq!(grant.card_ref, "el_always");
        assert_eq!(grant.scope, key("always").scope);
        assert_eq!(grant.programs, [PathBuf::from("/bin/pwd")]);
        assert_eq!(grant.worktrees, [PathBuf::from("/worktree")]);
        assert_eq!(grant.project_root, PathBuf::from("/project"));
        assert_eq!(
            grant.holder,
            crate::db::access_grant_rows::GrantHolder::Worker {
                agent_id: Some("agent".into()),
                scope_ref: "worker".into(),
            }
        );
    }
}
