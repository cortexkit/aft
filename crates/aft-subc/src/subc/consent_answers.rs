//! Keep a person's answer that comes just before AFT takes its question back.
//!
//! Cingulate leaves an answered card as it is and returns the answer in its
//! reply to `consent.withdraw`. The ask's row in aft.db is the only thing that
//! can turn that answer into access, so the row goes only when the reply says
//! that nobody answered. A lasting allow is saved as a permission at once. An
//! answer for one call waits up to a day for a repeat of that call.
use super::*;
use crate::db::DbMutex;
use std::sync::Weak;

type Db = Arc<DbMutex>;

/// How soon the sweep looks again at a lasting allow that it couldn't save.
const SAVE_RETRY_MS: i64 = 60 * 60 * 1000;

/// What the reply to `consent.withdraw` says about the card.
pub(in crate::subc) enum Withdrawn {
    /// Nobody answered it: it is withdrawn or expired, its asker or head is
    /// gone, or Cingulate doesn't know it.
    Closed,
    Answered {
        settled: Settlement,
        record: Value,
    },
    /// There is no usable reply, so the card may still be open or answered.
    Unknown(String),
}

impl Withdrawn {
    pub(in crate::subc) fn read(reply: Result<Value, ConsentError>) -> Self {
        let record = match reply {
            Ok(record) => record,
            Err(ConsentError::Refused { code, .. }) if card_unknown(&code) => {
                return Self::Closed;
            }
            Err(error) => return Self::Unknown(format!("{error:?}")),
        };
        match decode_record(&record) {
            Ok(Settlement::Refused(_)) => Self::Closed,
            Ok(Settlement::Pending) => Self::Unknown("Cingulate returned an open card".into()),
            Ok(settled) => Self::Answered { settled, record },
            Err(error) => Self::Unknown(format!("{error:?}")),
        }
    }
}

/// The session whose authority an answer is saved with.
pub(super) struct Asker {
    ctx: Arc<AppContext>,
    identity: RouteIdentity,
}

impl Asker {
    fn run_ended(&self) -> bool {
        self.identity
            .run_scope
            .get()
            .is_some_and(|run| run.revoked())
    }
}

/// One ask whose card was withdrawn.
pub(super) struct Taken {
    pub(super) key: AskKey,
    pub(super) call_key: String,
    pub(super) elicitation: String,
    /// `None` when the row can't be read as a request any more. Its answer then
    /// counts only for a repeat of the call.
    pub(super) prep: Option<Prepared>,
}

/// Save a lasting allow, or leave the answer to a repeat of its call.
pub(super) async fn keep(
    db: &Db,
    asker: Option<&Asker>,
    ask: Taken,
    settled: &Settlement,
    record: &Value,
    now: i64,
) -> Result<(), String> {
    let Taken {
        key,
        call_key,
        elicitation,
        prep,
    } = ask;
    let lasting = match &prep {
        Some(prep) => lasting_allow(prep, settled, record).await,
        None => None,
    };
    let lasts = lasting.is_some();
    if let (Some(asker), Some(prep), Some(lasting)) = (asker, prep, lasting) {
        let save = save_scope_answer(
            &asker.ctx,
            &asker.identity,
            Arc::clone(db),
            prep,
            lasting,
            elicitation,
        );
        // A path on a stalled disk must not stop the sweep. The save itself
        // runs on, and its transaction uses up the ask only once.
        if tokio::time::timeout(UNARY_TIMEOUT, save).await.is_err() {
            log::warn!("saving a permission that was answered late takes too long");
        }
    }
    let run_ended = asker.is_some_and(Asker::run_ended);
    let answered_at = record
        .get("answered_at_ms")
        .and_then(Value::as_i64)
        .filter(|at| *at <= now)
        .unwrap_or(now);
    let day_ago = now.saturating_sub(expiry::IDLE_MS);
    let scope = key.scope.clone();
    let unsaved = expiry::blocking(db, move |conn| {
        if run_ended || crate::db::access_grants::scope_ended(conn, &key.scope)? {
            expiry::discard_card(conn, &key, &call_key)?;
        } else if lasts {
            // Still here only if it couldn't be saved. A call that needs this
            // permission, a new bind and the next sweep each try again.
            expiry::touch(conn, &key, &call_key, day_ago + SAVE_RETRY_MS)?;
            return Ok(asks::get(conn, &key)?
                .is_some_and(|row| row.call_key.as_deref() == Some(&call_key)));
        } else if answered_at < day_ago {
            expiry::discard_card(conn, &key, &call_key)?;
        } else {
            asks::leave(conn, &key, &call_key, answered_at)?;
        }
        Ok(false)
    })
    .await?;
    if unsaved {
        // A worker's asks are read again only at the first bind of its scope.
        REATTACHED
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&(scope.owner, scope.scope_ref, scope.epoch));
    }
    Ok(())
}

/// Settle the ask of a call that ended and withdrew its card.
pub(super) async fn after_withdrawal(
    call: &HeldCall,
    prep: &Prepared,
    elicitation: &str,
    reply: Result<Value, ConsentError>,
) {
    let Some(ctx) = call.executor.actor_context(&call.identity.root) else {
        return;
    };
    let Some(db) = ctx.db() else {
        return;
    };
    let asker = Asker {
        ctx,
        identity: call.identity.clone(),
    };
    let now = expiry::wall_now();
    let kept = match Withdrawn::read(reply) {
        Withdrawn::Closed => return discard(call, prep).await,
        Withdrawn::Unknown(_) if asker.run_ended() => return discard(call, prep).await,
        Withdrawn::Answered { settled, record } => {
            let ask = Taken {
                key: prep.key.clone(),
                call_key: prep.call_key.clone(),
                elicitation: elicitation.to_owned(),
                prep: Some(prep.clone()),
            };
            keep(&db, Some(&asker), ask, &settled, &record, now).await
        }
        // The sweep withdraws a file card again and reads that reply.
        Withdrawn::Unknown(_) if prep.grant.file().is_some() => Ok(()),
        Withdrawn::Unknown(_) => {
            let key = prep.key.clone();
            let call_key = prep.call_key.clone();
            expiry::blocking(&db, move |conn| asks::leave(conn, &key, &call_key, now)).await
        }
    };
    if let Err(error) = kept {
        log::warn!("the answer to {elicitation} could not be kept: {error}");
    }
}

/// Who asked, for the sweep: it finds only rows, and saving a permission needs
/// the identity that the session was bound with.
struct Remembered {
    db: Weak<DbMutex>,
    executor: Weak<Executor>,
    identity: RouteIdentity,
}

/// By call key. An entry lives as long as its ask is open.
static ASKERS: LazyLock<StdMutex<HashMap<String, Remembered>>> =
    LazyLock::new(|| StdMutex::new(HashMap::new()));

fn askers() -> std::sync::MutexGuard<'static, HashMap<String, Remembered>> {
    ASKERS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

pub(super) fn remember(
    executor: &Arc<Executor>,
    db: &Db,
    identity: &RouteIdentity,
    call_key: &str,
) {
    // The asks of a program end with its run, long before the sweep.
    if identity.run_owner.is_some() || identity.run_scope.get().is_some() {
        return;
    }
    askers().insert(
        call_key.to_owned(),
        Remembered {
            db: Arc::downgrade(db),
            executor: Arc::downgrade(executor),
            identity: detached(identity),
        },
    );
}

/// After a restart, a session's file asks are known again once it binds.
pub fn remember_open(executor: &Arc<Executor>, ctx: &AppContext, identity: &RouteIdentity) {
    let Some(db) = ctx.db() else {
        return;
    };
    let records = {
        let Ok(conn) = db.lock() else {
            return;
        };
        asks::for_scope(&conn, &access_grants::scope_key(identity)).unwrap_or_default()
    };
    for record in records {
        if let (Some(call_key), Some(Permission::File(_))) = (record.call_key, record.pending) {
            remember(executor, &db, identity, &call_key);
        }
    }
}

/// A copy that shares nothing with the route: the runner's notices count a
/// route as open for as long as anything holds its identity.
fn detached(identity: &RouteIdentity) -> RouteIdentity {
    RouteIdentity::new(Arc::new(RouteIdentityData {
        output_scope: Default::default(),
        root: identity.root.clone(),
        project_root: identity.project_root.clone(),
        harness: identity.harness.clone(),
        session: identity.session.clone(),
        role: identity.role,
        trust: identity.trust.clone(),
        spawn_principal: identity.spawn_principal.clone(),
        consumer_elicitation_capable: identity.consumer_elicitation_capable,
        held_reply: identity.held_reply,
        held_update: identity.held_update,
        call_keepalive: identity.call_keepalive,
        call_yield: identity.call_yield,
        held_release: identity.held_release,
        tool_result_body: identity.tool_result_body,
        disabled_tools: Arc::clone(&identity.disabled_tools),
        scope: identity.scope.clone(),
        call_mode: identity.call_mode.clone(),
        run_scope: Default::default(),
        made_tool_call: AtomicBool::new(true),
        run_owner: None,
    }))
}

/// Who asked under `call_key`, if its project is still loaded with this database.
pub(super) fn asker(db: &Db, key: &AskKey, call_key: &str) -> Option<Asker> {
    let askers = askers();
    let known = askers.get(call_key)?;
    let ctx = known
        .executor
        .upgrade()?
        .actor_context(&known.identity.root)?;
    let same = access_grants::scope_key(&known.identity) == key.scope
        && ctx.db().is_some_and(|current| Arc::ptr_eq(&current, db));
    same.then(|| Asker {
        ctx,
        identity: known.identity.clone(),
    })
}

/// Drop the askers whose asks in `db` are closed.
pub(super) async fn forget_closed(db: &Db) -> Result<(), String> {
    let mut known: HashSet<String> = {
        let mut askers = askers();
        askers.retain(|_, asker| asker.db.strong_count() > 0);
        askers
            .iter()
            .filter(|(_, asker)| std::ptr::eq(asker.db.as_ptr(), Arc::as_ptr(db)))
            .map(|(call_key, _)| call_key.clone())
            .collect()
    };
    if known.is_empty() {
        return Ok(());
    }
    let open: Vec<String> = expiry::blocking(db, |conn| {
        conn.prepare("SELECT call_key FROM access_asks WHERE call_key IS NOT NULL")?
            .query_map([], |row| row.get(0))?
            .collect()
    })
    .await?;
    for call_key in open {
        known.remove(&call_key);
    }
    askers().retain(|call_key, _| !known.contains(call_key));
    Ok(())
}
