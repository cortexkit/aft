//! Expire unattended file-access asks without racing a retry of the same call,
//! and without losing an answer that came just before.
use super::answers::{self, Withdrawn};
use super::{ConsentError, ConsentTransport, HeldCall, Hold, Prepared, SubcConsentTransport};
use crate::context::App;
use crate::db::access_asks::{self as asks, AskKey};
use crate::db::access_grants::ScopeKey;
use crate::db::DbMutex;
use aft_base::awake_time::{process_elapsed, RETURN_GRACE};
use rusqlite::{params, Connection};
#[cfg(test)]
use serde_json::json;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::watch;

#[path = "consent_expiry/orphaned_escape.rs"]
mod orphaned_escape;
pub(super) use orphaned_escape::{attach_escape_retry, link_escape_card};

/// An agent that asked has ended its turn and waits for the answer, and nobody
/// tells it that AFT took the question back. So a question stays long enough for
/// a person who is away for the day.
pub const IDLE_MS: i64 = 24 * 60 * 60 * 1000;
const SWEEP_PERIOD: Duration = Duration::from_secs(60);
const SWEEP_BUDGET: Duration = Duration::from_secs(5);
const ROW_LIMIT: i64 = 32;

type Db = Arc<DbMutex>;

enum Lease {
    Waiting(usize),
    Withdrawing(watch::Sender<()>),
}

static LEASES: LazyLock<Mutex<HashMap<AskKey, Lease>>> = LazyLock::new(Mutex::default);

pub(super) struct Guard(AskKey);

impl Drop for Guard {
    fn drop(&mut self) {
        let mut leases = LEASES.lock().unwrap();
        match leases.get_mut(&self.0) {
            Some(Lease::Waiting(count)) if *count > 1 => *count -= 1,
            _ => {
                leases.remove(&self.0);
            }
        }
    }
}

pub(super) struct CallUse {
    guard: Option<Guard>,
    row: Option<(Db, String)>,
}

impl CallUse {
    pub(super) fn remember(&mut self, call: &HeldCall, prep: &Prepared) {
        self.row = call
            .executor
            .actor_context(&call.identity.root)
            .and_then(|ctx| ctx.db())
            .map(|db| (db, prep.call_key.clone()));
        if let Some((db, call_key)) = &self.row {
            answers::remember(&call.executor, db, &call.identity, call_key);
        }
    }

    pub(super) async fn finish(mut self) {
        if let Some(done) = self.persist_last_use() {
            let _ = done.await;
        }
    }

    fn persist_last_use(&mut self) -> Option<tokio::task::JoinHandle<()>> {
        let (db, call_key) = self.row.take()?;
        let guard = self.guard.take().unwrap();
        let now = wall_now();
        // Keep the sweep excluded until the last-use time is durable, even if
        // the waiting future was cancelled. Never take aft.db on the runtime.
        Some(tokio::task::spawn_blocking(move || {
            if let Ok(conn) = db.lock() {
                let _ = touch(&conn, &guard.0, &call_key, now);
            }
            drop(guard);
        }))
    }
}

impl Drop for CallUse {
    fn drop(&mut self) {
        self.persist_last_use();
    }
}

pub(super) async fn watch(key: AskKey) -> CallUse {
    loop {
        let mut released = match join(&key) {
            Ok(guard) => {
                return CallUse {
                    guard: Some(guard),
                    row: None,
                }
            }
            Err(released) => released,
        };
        // The sweep drops its sender only after completing the attempt. Read
        // aft.db after that point so a retry cannot await a withdrawn card.
        let _ = released.changed().await;
    }
}

fn join(key: &AskKey) -> Result<Guard, watch::Receiver<()>> {
    let mut leases = LEASES.lock().unwrap();
    match leases.entry(key.clone()).or_insert(Lease::Waiting(0)) {
        Lease::Waiting(count) => *count += 1,
        Lease::Withdrawing(released) => return Err(released.subscribe()),
    }
    Ok(Guard(key.clone()))
}

pub(super) async fn watch_reconciliation(db: &Db, prep: &Prepared) -> Option<Guard> {
    let guard = join(&prep.key).ok()?;
    let key = prep.key.clone();
    let call_key = prep.call_key.clone();
    // Recovery is not a retry of the tool. Don't re-publish an old row with
    // no elicitation id just because the scope bound before the first sweep.
    let cutoff = wall_now().saturating_sub(IDLE_MS);
    blocking(db, move |conn| {
        conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM access_asks WHERE owner=?1 AND scope_ref=?2
             AND epoch=?3 AND args_hash=?4 AND call_key=?5 AND created_at>=?6)",
            params![
                key.scope.owner,
                key.scope.scope_ref,
                key.scope.epoch.to_string(),
                key.args_hash,
                call_key,
                cutoff
            ],
            |row| row.get::<_, bool>(0),
        )
    })
    .await
    .ok()?
    .then_some(guard)
}

pub(super) async fn watch_parked(db: &Db, key: &AskKey, call_key: &str) -> Option<CallUse> {
    let waiting = watch(key.clone()).await;
    let key = key.clone();
    let call_key = call_key.to_owned();
    // The sweep may already have withdrawn the parked card. In that case the
    // run must not withdraw it again or remove a fresh row for these arguments.
    blocking(db, move |conn| {
        let row = crate::db::access_asks::get(conn, &key)?;
        Ok(row.is_some_and(|row| row.call_key.as_ref() == Some(&call_key)))
    })
    .await
    .ok()?
    .then_some(waiting)
}

fn begin_withdrawal(key: &AskKey) -> Option<Guard> {
    let mut leases = LEASES.lock().unwrap();
    if leases.contains_key(key) {
        return None;
    }
    leases.insert(key.clone(), Lease::Withdrawing(watch::channel(()).0));
    Some(Guard(key.clone()))
}

pub(super) fn wall_now() -> i64 {
    crate::db::call_ledger::now_ms()
}

// No reader needs the original creation time. Keep the existing column name
// and schema so an older AFT can open the same database after a rollback.
pub fn touch(conn: &Connection, key: &AskKey, call_key: &str, now: i64) -> rusqlite::Result<()> {
    conn.execute(
        "UPDATE access_asks SET created_at=MAX(created_at,?6)
         WHERE owner=?1 AND scope_ref=?2 AND epoch=?3 AND args_hash=?4 AND call_key=?5",
        params![
            key.scope.owner,
            key.scope.scope_ref,
            key.scope.epoch.to_string(),
            key.args_hash,
            call_key,
            now
        ],
    )?;
    Ok(())
}

#[derive(Clone)]
struct Candidate {
    rowid: i64,
    key: AskKey,
    call_key: String,
    elicitation: Option<String>,
    last_use: i64,
    /// The card needs no withdrawal; the row only waited for a repeat of its call.
    left: bool,
    ended_call: Option<String>,
}

fn candidates(
    conn: &Connection,
    cursor: i64,
    limit: i64,
    before_restart: Option<i64>,
    ended_only: bool,
) -> rusqlite::Result<Vec<Candidate>> {
    let mut stmt = conn.prepare(
        "SELECT rowid,owner,scope_ref,epoch,args_hash,call_key,elicitation_id,created_at,holder IS ?3,
                CASE WHEN json_extract(pending,'$._aft_ledger.withdraw')=1
                     THEN json_extract(pending,'$._aft_ledger.key') END AS ended_call
         FROM access_asks WHERE rowid>?1 AND call_key IS NOT NULL
         AND ((NOT ?5 AND ?4 IS NULL AND (json_extract(pending,'$.mode') IN ('read','write') OR holder IS ?3))
              OR ((?5 AND ended_call IS NOT NULL OR NOT ?5 AND created_at<=?4 AND ended_call IS NULL)
                  AND holder IS NOT ?3 AND elicitation_id IS NOT NULL
                  AND json_extract(pending,'$.escapes_level') IS NOT NULL))
         ORDER BY rowid LIMIT ?2",
    )?;
    let rows = stmt.query_map(
        params![cursor, limit, asks::LEFT, before_restart, ended_only],
        |row| {
            let epoch: String = row.get(3)?;
            let epoch = epoch.parse().map_err(|error| {
                rusqlite::Error::FromSqlConversionFailure(
                    3,
                    rusqlite::types::Type::Text,
                    Box::new(error),
                )
            })?;
            Ok(Candidate {
                rowid: row.get(0)?,
                key: AskKey {
                    scope: ScopeKey {
                        owner: row.get(1)?,
                        scope_ref: row.get(2)?,
                        epoch,
                    },
                    args_hash: row.get(4)?,
                },
                call_key: row.get(5)?,
                elicitation: row.get(6)?,
                last_use: row.get(7)?,
                left: row.get(8)?,
                ended_call: row.get(9)?,
            })
        },
    )?;
    rows.collect()
}

impl Candidate {
    fn still_current(&self, conn: &Connection) -> rusqlite::Result<bool> {
        conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM access_asks WHERE rowid=?1 AND call_key=?2
             AND created_at=?3 AND elicitation_id IS ?4)",
            params![self.rowid, self.call_key, self.last_use, self.elicitation],
            |row| row.get(0),
        )
    }
}

/// Remove only this card, not a replacement another dispatch already opened.
pub(super) fn discard_card(
    conn: &Connection,
    key: &AskKey,
    call_key: &str,
) -> rusqlite::Result<()> {
    conn.execute(
        "DELETE FROM access_asks WHERE owner=?1 AND scope_ref=?2 AND epoch=?3 AND args_hash=?4 AND call_key=?5",
        params![key.scope.owner, key.scope.scope_ref, key.scope.epoch.to_string(), key.args_hash, call_key],
    )?;
    Ok(())
}

pub(super) async fn refile_withdrawn(call: &HeldCall, prep: &Prepared) -> Hold {
    // Cingulate can close the card without AFT receiving the reply, or AFT can
    // exit before deleting the row. A replay must ask again rather than treat
    // that withdrawal as the person's answer.
    let key = prep.key.clone();
    let call_key = prep.call_key.clone();
    match super::with_db(call, move |conn, _| discard_card(conn, &key, &call_key)).await {
        Ok(()) => Hold::Refile(prep.grant.clone()),
        Err(error) => Hold::Answer(super::unavailable_answer(call, &prep.grant, &error)),
    }
}

pub(super) async fn blocking<T: Send + 'static>(
    db: &Db,
    f: impl FnOnce(&Connection) -> rusqlite::Result<T> + Send + 'static,
) -> Result<T, String> {
    let db = Arc::clone(db);
    tokio::task::spawn_blocking(move || {
        let conn = db.lock().map_err(|_| "aft.db mutex poisoned")?;
        f(&conn).map_err(|e| e.to_string())
    })
    .await
    .map_err(|e| e.to_string())?
}

#[derive(Default)]
pub struct Sweep {
    // Page by rowid so live or failing asks at the front cannot starve the
    // remainder. Wrap at the end to retry rows that were skipped or failed.
    cursor: i64,
    // Remember which pass last saw each failed card, including rows skipped
    // while a waiter is active. Cards removed elsewhere disappear on wrap.
    pass: u64,
    failed: HashMap<String, u64>,
    open: HashMap<String, Observation>,
}

struct Observation {
    elicitation: Option<String>,
    since: Duration,
    pass: u64,
}

#[derive(Clone, Copy)]
pub struct SweepTime {
    pub wall_ms: i64,
    pub awake: Duration,
}

impl Sweep {
    pub async fn run(
        &mut self,
        db: &Db,
        transport: Option<&dyn ConsentTransport>,
        limit: i64,
        budget: Duration,
        time: SweepTime,
        now: impl Fn() -> Instant,
    ) -> Result<(), String> {
        let deadline = now() + budget;
        let cutoff = time.wall_ms.saturating_sub(IDLE_MS);
        let cursor = self.cursor;
        let rows = blocking(db, move |conn| candidates(conn, cursor, limit, None, false)).await?;
        let end = (rows.len() as i64) < limit;
        for row in rows {
            if now() >= deadline {
                return Ok(());
            }
            if let Some(pass) = self.failed.get_mut(&row.call_key) {
                *pass = self.pass;
            }
            // Wall time alone cannot show how long a card was visible. A new
            // card (or a new AFT process) starts a separate awake window.
            let observation =
                self.open
                    .entry(row.call_key.clone())
                    .or_insert_with(|| Observation {
                        elicitation: row.elicitation.clone(),
                        since: time.awake,
                        pass: self.pass,
                    });
            if observation.elicitation != row.elicitation {
                observation.elicitation.clone_from(&row.elicitation);
                observation.since = time.awake;
            }
            observation.pass = self.pass;
            if row.last_use >= cutoff || time.awake.saturating_sub(observation.since) < RETURN_GRACE
            {
                self.cursor = row.rowid;
                continue;
            }
            let Some(_guard) = begin_withdrawal(&row.key) else {
                self.cursor = row.rowid;
                continue;
            };
            // A waiter could have refreshed or replaced this candidate after
            // the SELECT but before the sweep acquired its exclusive lease.
            let candidate = row.clone();
            if !blocking(db, move |conn| candidate.still_current(conn)).await? {
                self.cursor = row.rowid;
                continue;
            }
            let remaining = deadline.saturating_duration_since(now());
            if remaining.is_zero() {
                return Ok(());
            }
            self.cursor = row.rowid;
            if let Some(id) = row.elicitation.as_ref().filter(|_| !row.left) {
                let timeout = remaining.min(super::UNARY_TIMEOUT);
                let reply = match transport {
                    Some(transport) => {
                        tokio::time::timeout(timeout, transport.withdraw_idle(id.clone(), timeout))
                            .await
                            .map_or_else(
                                |_| Withdrawn::Unknown("withdrawal timed out".into()),
                                Withdrawn::read,
                            )
                    }
                    None => Withdrawn::Unknown("Cingulate transport is unavailable".into()),
                };
                match reply {
                    Withdrawn::Closed => {}
                    Withdrawn::Unknown(error) => {
                        if self
                            .failed
                            .insert(row.call_key.clone(), self.pass)
                            .is_none()
                        {
                            log::warn!("idle consent.withdraw failed for {id}: {error}");
                        }
                        continue;
                    }
                    Withdrawn::Answered { settled, record } => {
                        self.failed.remove(&row.call_key);
                        let key = row.key.clone();
                        let saved = blocking(db, move |conn| asks::get(conn, &key)).await?;
                        let ask = answers::Taken {
                            key: row.key.clone(),
                            call_key: row.call_key.clone(),
                            elicitation: id.clone(),
                            prep: saved.and_then(super::open_prepared).map(|(prep, _)| prep),
                        };
                        let asker = answers::asker(db, &row.key, &row.call_key);
                        answers::keep(db, asker.as_ref(), ask, &settled, &record, time.wall_ms)
                            .await?;
                        continue;
                    }
                }
            }
            self.failed.remove(&row.call_key);
            self.open.remove(&row.call_key);
            blocking(db, move |conn| discard_card(conn, &row.key, &row.call_key)).await?;
        }
        if end {
            self.cursor = 0;
            self.failed.retain(|_, last_seen| *last_seen == self.pass);
            self.open
                .retain(|_, observation| observation.pass == self.pass);
            self.pass = self.pass.wrapping_add(1);
            answers::forget_closed(db).await?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn daemon_edge_idle_sweep_forgets_failed_withdrawals_for_removed_rows() {
        let dir = tempfile::tempdir().unwrap();
        let db = Arc::new(crate::db::DbMutex::new(
            crate::db::open(&dir.path().join("aft.db")).unwrap(),
        ));
        let key = AskKey {
            scope: ScopeKey {
                owner: "owner".into(),
                scope_ref: "worker".into(),
                epoch: 1,
            },
            args_hash: "arg".into(),
        };
        let permission = super::super::Permission::File(crate::access_policy::AccessGrant {
            path: dir.path().to_owned(),
            kind: crate::access_policy::GrantKind::File,
            operation: crate::access_policy::AccessOperation::Read,
        });
        {
            let conn = db.lock().unwrap();
            super::super::asks::open_permission(
                &conn,
                &key,
                "call",
                &json!({}),
                &json!({}),
                &permission,
                1,
            )
            .unwrap();
            super::super::asks::set_elicitation(&conn, &key, "call", "card").unwrap();
        }
        let mut sweep = Sweep::default();
        let now = Instant::now();
        let wall_ms = IDLE_MS + 2;
        sweep
            .run(
                &db,
                None,
                2,
                SWEEP_BUDGET,
                SweepTime {
                    wall_ms,
                    awake: Duration::ZERO,
                },
                || now,
            )
            .await
            .unwrap();
        let time = SweepTime {
            wall_ms,
            awake: RETURN_GRACE,
        };
        sweep
            .run(&db, None, 2, SWEEP_BUDGET, time, || now)
            .await
            .unwrap();
        assert!(
            sweep.failed.contains_key("call"),
            "the row's withdrawal failed"
        );

        discard_card(&db.lock().unwrap(), &key, "call").unwrap();
        sweep
            .run(&db, None, 2, SWEEP_BUDGET, time, || now)
            .await
            .unwrap();
        assert!(
            sweep.failed.is_empty(),
            "the removed card cannot fail again"
        );
    }
}

pub fn start(app: Arc<App>, path: PathBuf) -> watch::Sender<()> {
    let (running, mut shutdown) = watch::channel(());
    let started_ms = wall_now().saturating_sub(process_elapsed().as_millis() as i64);
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(SWEEP_PERIOD);
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut sweep = Sweep::default();
        let mut orphaned_escapes = orphaned_escape::Sweep::new(started_ms);
        let mut db = None;
        let mut local_card_recovery = None;
        loop {
            // Finish any withdrawal already sent before stopping the worker.
            tokio::select! {
                biased;
                _ = shutdown.changed() => break,
                _ = async {
                    match &mut local_card_recovery {
                        Some(recovery) => recovery.await,
                        None => std::future::pending().await,
                    }
                } => {
                    local_card_recovery = None;
                    continue;
                }
                _ = interval.tick() => {},
                _ = crate::db::call_ledger::approval_cards::WAKE.notified() => {},
            }
            if db.is_none() {
                let app = Arc::clone(&app);
                let path = path.clone();
                // Reuse the idle expiry worker's open and blocking hop. The
                // extra SELECT stops at the first card and never writes.
                db = match tokio::task::spawn_blocking(move || {
                    let db = app.open_db(&path)?;
                    let pending = super::secret_consent::probe_local_cards(&db);
                    Ok::<_, crate::db::OpenError>((db, pending))
                })
                .await
                {
                    Ok(Ok((db, pending))) => {
                        local_card_recovery =
                            super::secret_consent::recover_local_cards(&db, pending).map(Box::pin);
                        Some(db)
                    }
                    Ok(Err(crate::db::OpenError::Damaged(_))) => None,
                    Ok(Err(error)) => {
                        log::warn!("idle consent sweep could not open aft.db: {error}");
                        None
                    }
                    Err(error) => {
                        log::warn!("idle consent sweep database worker failed: {error}");
                        None
                    }
                };
            }
            if let Some(db) = &db {
                let transport = super::transport();
                let awake = process_elapsed();
                if let Err(error) = orphaned_escapes.run(db, transport.as_deref(), awake).await {
                    tracing::warn!(detail = %error, "could not close the approval cards of commands that ended with a restart");
                }
                if let Err(error) = sweep
                    .run(
                        db,
                        transport.as_deref(),
                        ROW_LIMIT,
                        SWEEP_BUDGET,
                        SweepTime {
                            wall_ms: wall_now(),
                            awake,
                        },
                        Instant::now,
                    )
                    .await
                {
                    log::warn!("idle consent sweep failed: {error}");
                }
            }
        }
    });
    running
}

pub(super) async fn withdraw_on_own_route(
    transport: Arc<SubcConsentTransport>,
    params: serde_json::Value,
    timeout: Duration,
) -> Result<serde_json::Value, ConsentError> {
    use subc_client_rs::{CallError, CallOptions};
    use subc_protocol::RouteTarget;
    let body = super::encode("consent.withdraw", &params)?;
    let consumer = transport.consumer().await?;
    // The authenticated AFT principal owns the card. Unlike a new request,
    // withdrawal needs no live asker scope or original bind session.
    let identity = subc_protocol::BindIdentity::new("aft-consent", "idle-file-access");
    let route_identity = transport.route_identity(super::ConsentRouteKey {
        harness: identity.harness.clone(),
        session: identity.session.clone(),
        project_root: PathBuf::new(),
        scope_owner: String::new(),
        scope_ref: String::new(),
        scope_epoch: None,
    });
    let gate = route_identity.state.gate.lock().await;
    let options = || CallOptions {
        timeout,
        route_retry_deadline: timeout,
        ..CallOptions::default()
    };
    let route = consumer
        .open_route(
            RouteTarget::ManagementSurface {
                module_id: super::CINGULATE_MODULE_ID.into(),
            },
            identity,
            options(),
        )
        .await
        .map_err(|error| ConsentError::Unavailable(error.to_string()))?;
    *route_identity
        .state
        .leases
        .lock()
        .unwrap()
        .entry(route)
        .or_default() += 1;
    drop(gate);
    let _lease = super::ConsentRoute {
        consumer: Arc::clone(&consumer),
        route: Some((route, route_identity)),
        runtime: transport.runtime.clone(),
    };
    let reply = consumer.request(&route, body, options()).await;
    match reply {
        Ok(bytes) => super::decode_result(&bytes),
        Err(CallError::Module(body)) => Err(ConsentError::Refused {
            code: body.code,
            message: body.message,
        }),
        Err(error) => {
            transport.forget(&consumer).await;
            Err(ConsentError::Unavailable(error.to_string()))
        }
    }
}
