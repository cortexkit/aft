//! Close an escape card when its original command did not return after restart.
use super::*;
use crate::subc::consent::{card_unknown, sandbox_escape};

const RESTART_GRACE: Duration = Duration::from_secs(120);

pub(super) struct Sweep {
    started_ms: i64,
    cursor: i64,
}

impl Sweep {
    pub(super) fn new(started_ms: i64) -> Self {
        Self {
            started_ms,
            cursor: 0,
        }
    }

    pub(super) async fn run(
        &mut self,
        db: &Db,
        transport: Option<&dyn ConsentTransport>,
        awake: Duration,
    ) -> Result<(), String> {
        let Some(transport) = transport.filter(|_| awake >= RESTART_GRACE) else {
            return Ok(());
        };
        let deadline = Instant::now() + SWEEP_BUDGET;
        let cursor = self.cursor;
        let started_ms = self.started_ms;
        let rows = blocking(db, move |conn| {
            candidates(conn, cursor, ROW_LIMIT, Some(started_ms))
        })
        .await?;
        let end = (rows.len() as i64) < ROW_LIMIT;
        for row in rows {
            if Instant::now() >= deadline {
                return Ok(());
            }
            self.cursor = row.rowid;
            // A retry must take the same lease before reading the ask. Never
            // hold aft.db while talking to Cingulate.
            let Some(_guard) = begin_withdrawal(&row.key) else {
                continue;
            };
            let candidate = row.clone();
            let Some(ask) = blocking(db, move |conn| {
                if !candidate.still_current(conn)? {
                    return Ok(None);
                }
                Ok(asks::get(conn, &candidate.key)?.filter(|ask| {
                    ask.pending.as_ref().is_some_and(sandbox_escape::is_escape)
                        && !ask.holder_is_live()
                }))
            })
            .await?
            else {
                continue;
            };
            let Some(id) = ask.elicitation_id.clone() else {
                continue;
            };
            let timeout = deadline
                .saturating_duration_since(Instant::now())
                .min(super::super::UNARY_TIMEOUT);
            if timeout.is_zero() {
                return Ok(());
            }
            let record = match tokio::time::timeout(timeout, transport.withdraw_idle(id, timeout))
                .await
            {
                Ok(Ok(record)) if matches!(sandbox_escape::decode_record(&record), Ok(settled) if settled != super::super::Settlement::Pending) => {
                    Some(record)
                }
                Ok(Err(ConsentError::Refused { code, .. })) if card_unknown(&code) => None,
                // A later pass retries the same id after an uncertain withdrawal.
                _ => continue,
            };
            blocking(db, move |conn| {
                let tx = conn.unchecked_transaction()?;
                if row.still_current(&tx)? {
                    #[cfg(unix)]
                    if let Some(record) = record {
                        sandbox_escape::save_recovered(&tx, &ask, &record)?;
                    }
                    #[cfg(not(unix))]
                    let _ = record;
                    discard_card(&tx, &row.key, &row.call_key)?;
                }
                tx.commit()
            })
            .await?;
        }
        if end {
            self.cursor = 0;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::access_asks::Permission;
    use crate::subc::{ConsentCall, ConsentFuture};
    use serde_json::Value;

    struct Approvals {
        db: Db,
        attempts: Mutex<Vec<String>>,
        replies: HashMap<String, Value>,
        down: std::sync::atomic::AtomicBool,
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
            Box::pin(async move { reply })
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
        asks::open_permission(&conn, &key, name, &json!({}), request, permission, 1).unwrap();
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
