//! Durable admission and settlement for keyed tool-provider calls.
//!
//! All operations use the actor's existing connection. State changes and late
//! entries share a transaction: a crash cannot publish half a settlement.

#[path = "call_ledger/approval_cards.rs"]
pub mod approval_cards;

/// Coalesced post-commit hints; publishers still read durable ledger state.
pub static SETTLED: std::sync::LazyLock<tokio::sync::Notify> =
    std::sync::LazyLock::new(tokio::sync::Notify::new);

/// Wakes every waiter registered when a settlement commits, so waiting on it
/// never consumes the single wakeup [`SETTLED`] keeps for late-result
/// delivery. Nothing is stored for later waiters: register before reading the row.
pub static SETTLED_WATCH: std::sync::LazyLock<tokio::sync::Notify> =
    std::sync::LazyLock::new(tokio::sync::Notify::new);

fn settled() {
    #[cfg(test)]
    SETTLED_HINTS.with(|hints| hints.set(hints.get() + 1));
    SETTLED.notify_one();
    SETTLED_WATCH.notify_waiters();
}

pub(crate) type HeldResultProjector =
    fn(&RecordedFrame, Option<&[u8]>, bool) -> Result<RecordedFrame, String>;
static HELD_RESULT_PROJECTOR: std::sync::OnceLock<HeldResultProjector> = std::sync::OnceLock::new();
pub fn register_held_result_projector(project: HeldResultProjector) {
    let _ = HELD_RESULT_PROJECTOR.set(project);
}
#[cfg(any(test, feature = "test-support"))]
pub fn held_result_projector_registered() -> bool {
    HELD_RESULT_PROJECTOR.get().is_some()
}
#[rustfmt::skip]
test_support_visibility! {
pub(crate) fn project_held_result(
    frame: &RecordedFrame,
    source: Option<&[u8]>,
    structured: bool,
) -> Result<RecordedFrame, String> {
    HELD_RESULT_PROJECTOR
        .get()
        .ok_or_else(|| "held result projection unavailable".to_string())?(
        frame, source, structured
    )
}
}

#[cfg(test)]
use aft_base::private_storage::sqlite_integer::read_usize;
use aft_base::private_storage::sqlite_integer::{bind_u64, bind_usize, read_u64};
use cortexkit_role_tool_provider::late_results::{check_since, Cursor};
use cortexkit_role_tool_provider::withdraw::{CompletedResult, StartedOutcome, WithdrawAnswer};
use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use subc_protocol::{ErrorBody, FrameType};

pub const RETENTION_MS: i64 = 24 * 60 * 60 * 1000;
pub const SWEEP_BATCH: usize = 64;
/// The contract's retention bounds (CONTRACT.md section 7): at most this many
/// unacked results per session, and expired entries, which are counted per
/// custodian. The carrier holds custody even when another principal owns the
/// scope. The oldest entries are dropped first.
pub const UNACKED_RESULTS_MAX: usize = 1_000;
/// How many of one custodian's newest results keep their content. On a busy
/// computer a result with its copies takes about 60 KB (24 December 2026), so
/// this is about 600 MB, and more than an hour of calls.
pub const PAYLOADS_KEPT_MAX: usize = 10_000;
pub const EXPIRED_ENTRIES_MAX: usize = 1_000;
/// Most entries one `late_results` page reads, whatever `limit` asks for, so a
/// pull never walks an unbounded log.
pub const LATE_RESULTS_PAGE_MAX: u32 = 256;
/// The `not_started` reason of a held call that `tool.withdraw` settled.
pub const WITHDRAWN_REASON: &str = "withdrawn";
/// One trust-independent result snapshot per retained call, under the reply-size cap.
pub const MAX_TOOL_RESULT_SOURCE_BYTES: usize =
    cortexkit_role_tool_provider::result::MAX_RESULT_BYTES;

pub(super) const RESULT_SOURCE_MIGRATION: &str = r#"
ALTER TABLE call_ledger ADD COLUMN tool_result_source BLOB
    CHECK(tool_result_source IS NULL OR
        (typeof(tool_result_source) = 'blob' AND length(tool_result_source) > 0
            AND length(tool_result_source) < 3145728));
"#;

/// Non-terminal feed entries have their own cursor positions without changing
/// the admitted call or consuming its later terminal answer. Acked rows retain
/// their deduplication key until the call is removed.
pub(super) const HELD_UPDATES_MIGRATION: &str = r#"
CREATE TABLE IF NOT EXISTS call_ledger_updates (
    carrier TEXT NOT NULL, call_key TEXT NOT NULL, approval_key TEXT NOT NULL,
    ordinal INTEGER NOT NULL, custodian TEXT NOT NULL, seq INTEGER NOT NULL,
    event_id TEXT NOT NULL UNIQUE, settled_at INTEGER NOT NULL, entry TEXT,
    PRIMARY KEY(carrier,call_key,approval_key), UNIQUE(carrier,call_key,ordinal),
    FOREIGN KEY(carrier,call_key) REFERENCES call_ledger(carrier,call_key) ON DELETE CASCADE
);
CREATE INDEX IF NOT EXISTS idx_call_ledger_updates_cursor ON call_ledger_updates(custodian,seq);
"#;

pub fn record_running_update(
    conn: &Connection,
    key: &Key,
    approval_key: &str,
    now: i64,
) -> rusqlite::Result<bool> {
    use cortexkit_role_tool_provider::{
        late_results::LateEntry,
        result::{held_reasons, HeldReply},
    };
    let tx = rusqlite::Transaction::new_unchecked(conn, rusqlite::TransactionBehavior::Immediate)?;
    let exists: bool = tx.query_row("SELECT EXISTS(SELECT 1 FROM call_ledger_updates WHERE carrier=?1 AND call_key=?2 AND approval_key=?3)", params![key.carrier,key.call_key,approval_key], |row| row.get(0))?;
    if exists {
        return Ok(false);
    }
    let row = get(&tx, key)?.ok_or(rusqlite::Error::QueryReturnedNoRows)?;
    let first_held = row.frame.as_ref().is_some_and(|frame| {
        serde_json::from_slice::<Value>(&frame.body)
            .is_ok_and(|body| body["held"]["reason"] == held_reasons::CONSENT)
    });
    if !first_held || row.state != State::Prepared {
        return Err(rusqlite::Error::QueryReturnedNoRows);
    }
    let scope = row.scope.ok_or(rusqlite::Error::QueryReturnedNoRows)?;
    let custodian = row.custodian.ok_or(rusqlite::Error::QueryReturnedNoRows)?;
    let ordinal = tx.query_row("SELECT COALESCE(MAX(ordinal),0)+1 FROM call_ledger_updates WHERE carrier=?1 AND call_key=?2", params![key.carrier,key.call_key], |row| read_u64(row, 0))?;
    let event_id = cortexkit_role_tool_provider::catalog::composition_digest(&json!([
        key.carrier,
        key.call_key,
        scope.owner,
        scope.scope_ref,
        scope.scope_epoch,
        held_reasons::RUNNING,
        ordinal
    ]))
    .expect("held event identity is canonical JSON");
    let entry = LateEntry::new_held(
        &scope.owner,
        &scope.scope_ref,
        scope.scope_epoch,
        &custodian,
        &key.call_key,
        format!("held-{event_id}"),
        now.max(0) as u64,
        HeldReply::new(held_reasons::RUNNING),
    );
    entry
        .validate()
        .map_err(|error| rusqlite::Error::ToSqlConversionFailure(Box::new(error)))?;
    tx.execute("INSERT INTO call_ledger_ack(custodian,last_seq) VALUES (?1,1) ON CONFLICT(custodian) DO UPDATE SET last_seq=last_seq+1", [&custodian])?;
    let seq = head_seq(&tx, &custodian)?;
    tx.execute("INSERT INTO call_ledger_updates(carrier,call_key,approval_key,ordinal,custodian,seq,event_id,settled_at,entry) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9)", params![key.carrier,key.call_key,approval_key,bind_u64(ordinal)?,custodian,bind_u64(seq)?,entry.event_id,now,serde_json::to_string(&entry).expect("held entry is JSON")])?;
    enforce_retention_bounds(&tx, &custodian, &scope)?;
    tx.commit()?;
    Ok(true)
}

pub(super) fn migrate_result_source(conn: &Connection) -> rusqlite::Result<()> {
    let present: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM pragma_table_info('call_ledger') WHERE name='tool_result_source')", [], |row| row.get(0),
    )?;
    if !present {
        conn.execute_batch(RESULT_SOURCE_MIGRATION)?;
    }
    Ok(())
}

/// Add wake provenance outside the versioned migrations. Older builds can
/// ignore the column, and their rows keep NULL rather than guessing from a
/// terminal result whether the caller received a held reply.
///
/// The index serves the late-result publisher, which looks for newly settled
/// held calls after every settlement. It covers only those few rows, so an
/// ordinary settlement never writes to it. Older builds keep it up to date.
pub(super) fn ensure_first_reply_held(conn: &Connection) -> rusqlite::Result<()> {
    fn present(conn: &Connection) -> rusqlite::Result<bool> {
        conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM pragma_table_info('call_ledger') WHERE name='first_reply_held')",
            [],
            |row| row.get(0),
        )
    }
    if !present(conn)? {
        let tx =
            rusqlite::Transaction::new_unchecked(conn, rusqlite::TransactionBehavior::Immediate)?;
        // Another opener may have added the column while we waited for the lock.
        if !present(&tx)? {
            tx.execute_batch("ALTER TABLE call_ledger ADD COLUMN first_reply_held INTEGER")?;
        }
        tx.commit()?;
    }
    conn.execute_batch(
        "CREATE INDEX IF NOT EXISTS idx_call_ledger_held_settled ON call_ledger(settled_at)
           WHERE state='Settled' AND first_reply_held=1;
         CREATE INDEX IF NOT EXISTS idx_call_ledger_session
           ON call_ledger(custodian,scope_ref,seq)",
    )
}

/// One process-wide cursor identity, deliberately never persisted in aft.db.
/// Reconnecting or binding another project must not look like a restart.
pub fn provider_incarnation() -> &'static str {
    static INCARNATION: std::sync::LazyLock<String> = std::sync::LazyLock::new(new_event_id);
    INCARNATION.as_str()
}
// The `acked` column is kept for schema compatibility. A feed ack advances the
// cursor and deletes rows rather than marking them in the ledger.
pub(super) const MIGRATION: &str = r#"
CREATE TABLE IF NOT EXISTS call_ledger (
    carrier TEXT NOT NULL,
    call_key TEXT NOT NULL,
    digest TEXT NOT NULL,
    state TEXT NOT NULL CHECK(state IN ('Prepared','Authorized','DispatchStarted','Settled')),
    owner TEXT,
    scope_ref TEXT,
    scope_epoch INTEGER,
    custodian TEXT,
    task_id TEXT,
    withdraw_answer BLOB,
    frame_type TEXT,
    frame_body BLOB,
    outcome TEXT,
    event_id TEXT NOT NULL,
    settled_at INTEGER,
    seq INTEGER,
    acked INTEGER NOT NULL DEFAULT 0,
    late_entry TEXT,
    recovered INTEGER NOT NULL DEFAULT 0,
    PRIMARY KEY(carrier, call_key),
    CHECK ((owner IS NULL AND scope_ref IS NULL AND scope_epoch IS NULL AND custodian IS NULL)
        OR (owner IS NOT NULL AND scope_ref IS NOT NULL AND scope_epoch IS NOT NULL AND custodian IS NOT NULL AND custodian = owner))
);
CREATE INDEX IF NOT EXISTS idx_call_ledger_retention ON call_ledger(state, settled_at);
CREATE INDEX IF NOT EXISTS idx_call_ledger_custodian ON call_ledger(custodian, seq);
CREATE INDEX IF NOT EXISTS idx_call_ledger_task ON call_ledger(task_id);
CREATE TABLE IF NOT EXISTS call_ledger_ack (
    custodian TEXT PRIMARY KEY,
    through_seq INTEGER NOT NULL DEFAULT 0,
    last_seq INTEGER NOT NULL DEFAULT 0
);
"#;

pub(super) const CARRIER_CUSTODY_SCHEMA_VERSION: u32 = 29;

/// Relax the owner/custodian equality without changing any existing custody.
/// Save the child rows before dropping the old table: foreign-key cascades
/// would otherwise discard rows in `call_ledger_updates` during the rebuild.
pub(super) fn migrate_carrier_custody(conn: &Connection) -> rusqlite::Result<()> {
    conn.execute_batch(r#"
        CREATE TABLE call_ledger_next (
            carrier TEXT NOT NULL, call_key TEXT NOT NULL, digest TEXT NOT NULL,
            state TEXT NOT NULL CHECK(state IN ('Prepared','Authorized','DispatchStarted','Settled')),
            owner TEXT, scope_ref TEXT, scope_epoch INTEGER, custodian TEXT,
            task_id TEXT, withdraw_answer BLOB, frame_type TEXT, frame_body BLOB,
            outcome TEXT, event_id TEXT NOT NULL, settled_at INTEGER, seq INTEGER,
            acked INTEGER NOT NULL DEFAULT 0, late_entry TEXT, recovered INTEGER NOT NULL DEFAULT 0,
            tool_result_source BLOB CHECK(tool_result_source IS NULL OR
                (typeof(tool_result_source) = 'blob' AND length(tool_result_source) > 0
                    AND length(tool_result_source) < 3145728)),
            PRIMARY KEY(carrier,call_key),
            CHECK ((owner IS NULL AND scope_ref IS NULL AND scope_epoch IS NULL AND custodian IS NULL)
                OR (owner IS NOT NULL AND scope_ref IS NOT NULL AND scope_epoch IS NOT NULL AND custodian IS NOT NULL))
        );
        INSERT INTO call_ledger_next SELECT carrier,call_key,digest,state,owner,scope_ref,scope_epoch,custodian,
            task_id,withdraw_answer,frame_type,frame_body,outcome,event_id,settled_at,seq,acked,late_entry,recovered,tool_result_source FROM call_ledger;
        CREATE TEMP TABLE call_ledger_updates_saved AS SELECT * FROM call_ledger_updates;
        DROP TABLE call_ledger_updates;
        DROP TABLE call_ledger;
        ALTER TABLE call_ledger_next RENAME TO call_ledger;
        CREATE INDEX idx_call_ledger_retention ON call_ledger(state,settled_at);
        CREATE INDEX idx_call_ledger_custodian ON call_ledger(custodian,seq);
        CREATE INDEX idx_call_ledger_task ON call_ledger(task_id);
    "#)?;
    conn.execute_batch(HELD_UPDATES_MIGRATION)?;
    conn.execute_batch("INSERT INTO call_ledger_updates SELECT * FROM call_ledger_updates_saved; DROP TABLE call_ledger_updates_saved;")
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Key {
    pub carrier: String,
    pub call_key: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScopeIdentity {
    pub owner: String,
    #[serde(rename = "ref")]
    pub scope_ref: String,
    pub scope_epoch: u64,
}

impl ScopeIdentity {
    /// Whether a route under this scope still speaks for a call recorded under
    /// `recorded`: the same owner and ref, at the call's epoch or a newer one.
    ///
    /// When the owner changes a live scope, the daemon gives it a higher epoch
    /// and refuses every route under the old one. The caller that made the
    /// call then only has routes with the higher epoch. An older epoch never
    /// qualifies: it belongs to a state of the scope that ended before the call.
    pub fn continues(&self, recorded: &Self) -> bool {
        self.owner == recorded.owner
            && self.scope_ref == recorded.scope_ref
            && self.scope_epoch >= recorded.scope_epoch
    }

    /// Whether a route under `route` may withdraw a call made under `recorded`:
    /// see [`ScopeIdentity::continues`]. `None` is a route or call without a
    /// scope, and those only go with each other.
    pub fn may_withdraw(route: Option<&Self>, recorded: Option<&Self>) -> bool {
        match (route, recorded) {
            (Some(route), Some(recorded)) => route.continues(recorded),
            (None, None) => true,
            (Some(_), None) | (None, Some(_)) => false,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum State {
    Prepared,
    Authorized,
    DispatchStarted,
    Settled,
}
impl State {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Prepared => "Prepared",
            Self::Authorized => "Authorized",
            Self::DispatchStarted => "DispatchStarted",
            Self::Settled => "Settled",
        }
    }
}

#[derive(Clone, Debug)]
pub struct RecordedFrame {
    pub ty: FrameType,
    pub body: Vec<u8>,
}
impl RecordedFrame {
    fn type_name(&self) -> &'static str {
        match self.ty {
            FrameType::Response => "Response",
            FrameType::StreamEnd => "StreamEnd",
            _ => "Error",
        }
    }
}

#[derive(Clone, Debug)]
pub struct Row {
    pub key: Key,
    pub digest: String,
    pub state: State,
    pub scope: Option<ScopeIdentity>,
    pub custodian: Option<String>,
    pub task_id: Option<String>,
    pub withdraw_answer: Option<Vec<u8>>,
    pub frame: Option<RecordedFrame>,
    pub outcome: Option<String>,
    pub event_id: String,
    pub settled_at: Option<i64>,
    pub seq: Option<u64>,
    pub late_entry: Option<String>,
    pub tool_result_source: Option<Vec<u8>>,
}

pub fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as i64
}

pub fn get(conn: &Connection, key: &Key) -> rusqlite::Result<Option<Row>> {
    get_impl(conn, key, false)
}

pub fn contains_key(conn: &Connection, key: &Key) -> rusqlite::Result<bool> {
    conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM call_ledger WHERE carrier=?1 AND call_key=?2)",
        params![key.carrier, key.call_key],
        |r| r.get(0),
    )
}

fn get_impl(conn: &Connection, key: &Key, include_source: bool) -> rusqlite::Result<Option<Row>> {
    let sql = if include_source {
        "SELECT digest,state,owner,scope_ref,scope_epoch,task_id,withdraw_answer,frame_type,frame_body,outcome,event_id,settled_at,seq,late_entry,custodian,tool_result_source FROM call_ledger WHERE carrier=?1 AND call_key=?2"
    } else {
        "SELECT digest,state,owner,scope_ref,scope_epoch,task_id,withdraw_answer,frame_type,frame_body,outcome,event_id,settled_at,seq,late_entry,custodian FROM call_ledger WHERE carrier=?1 AND call_key=?2"
    };
    let mut stmt = conn.prepare_cached(sql)?;
    stmt.query_row(params![key.carrier, key.call_key], |r| {
        let owner: Option<String> = r.get(2)?;
        let ty: Option<String> = r.get(7)?;
        let body: Option<Vec<u8>> = r.get(8)?;
        Ok(Row {
            key: key.clone(),
            digest: r.get(0)?,
            state: match r.get::<_, String>(1)?.as_str() {
                "Prepared" => State::Prepared,
                "Authorized" => State::Authorized,
                "DispatchStarted" => State::DispatchStarted,
                _ => State::Settled,
            },
            scope: owner
                .map(|owner| {
                    Ok::<_, rusqlite::Error>(ScopeIdentity {
                        owner,
                        scope_ref: r.get(3)?,
                        scope_epoch: read_u64(r, 4)?,
                    })
                })
                .transpose()?,
            task_id: r.get(5)?,
            withdraw_answer: r.get(6)?,
            frame: ty.zip(body).map(|(ty, body)| RecordedFrame {
                ty: match ty.as_str() {
                    "Response" => FrameType::Response,
                    "StreamEnd" => FrameType::StreamEnd,
                    _ => FrameType::Error,
                },
                body,
            }),
            outcome: r.get(9)?,
            event_id: r.get(10)?,
            settled_at: r.get(11)?,
            seq: r
                .get::<_, Option<i64>>(12)?
                .map(|seq| {
                    u64::try_from(seq)
                        .map_err(|_| rusqlite::Error::IntegralValueOutOfRange(12, seq))
                })
                .transpose()?,
            late_entry: r.get(13)?,
            custodian: r.get(14)?,
            tool_result_source: if include_source { r.get(15)? } else { None },
        })
    })
    .optional()
}

/// Replay alone loads the extra source; custody and maintenance keep reading the
/// original terminal bytes without pulling image blobs into their scans.
pub fn get_for_replay(conn: &Connection, key: &Key) -> rusqlite::Result<Option<Row>> {
    get_impl(conn, key, true)
}

fn load_tool_result_source(conn: &Connection, key: &Key) -> rusqlite::Result<Option<Vec<u8>>> {
    conn.query_row(
        "SELECT tool_result_source FROM call_ledger WHERE carrier=?1 AND call_key=?2",
        params![key.carrier, key.call_key],
        |record| record.get(0),
    )
    .optional()
    .map(Option::flatten)
}

pub enum Admission {
    New,
    Repeat(Row),
    Conflict,
}

/// Committed admission whose journal record must be appended before dispatch
/// or reply. Finish it after releasing the shared connection.
#[must_use]
pub struct AdmissionWrite<T> {
    result: T,
    new: Option<(Option<State>, Option<super::store_journal::CommittedLine>)>,
}

impl<T> AdmissionWrite<T> {
    pub fn finish(self) -> T {
        if let Some((state, line)) = self.new {
            super::store_journal::append(line);
            if let Some(state) = state {
                crash_point(state);
            } else {
                settled();
            }
            aft_base::scope_watch_events::changed(aft_base::scope_watch_events::Source::Held);
        }
        self.result
    }
}

type VisitResult = Option<(Admission, Option<String>)>;

pub fn admit(
    conn: &Connection,
    key: &Key,
    digest: &str,
    scope: Option<&ScopeIdentity>,
    state: State,
) -> rusqlite::Result<Admission> {
    admit_with_tool_result_source(conn, key, digest, scope, state, false)
}

pub fn admit_with_tool_result_source(
    conn: &Connection,
    key: &Key,
    digest: &str,
    scope: Option<&ScopeIdentity>,
    state: State,
    include_body: bool,
) -> rusqlite::Result<Admission> {
    admit_with_event_id(conn, key, digest, scope, state, include_body)
        .map(|(admission, _)| admission)
}

/// The event id is returned for new rows so deferred cleanup cannot settle a
/// later call that reused the same key after acknowledgement.
pub fn admit_with_event_id(
    conn: &Connection,
    key: &Key,
    digest: &str,
    scope: Option<&ScopeIdentity>,
    state: State,
    include_body: bool,
) -> rusqlite::Result<(Admission, Option<String>)> {
    visit(conn, key, digest, scope, Some(state), include_body, None).map(|write| {
        write
            .finish()
            .expect("admission permits creating an absent key")
    })
}

/// One admission visit at `now`: expire the key's settled result if it is due,
/// then decide. With no initial state, check the exact replay or conflict
/// under the same transaction as admission, but leave an absent key unclaimed.
pub fn admit_or_probe(
    conn: &Connection,
    key: &Key,
    digest: &str,
    scope: Option<&ScopeIdentity>,
    state: Option<State>,
    include_body: bool,
    now: i64,
) -> rusqlite::Result<VisitResult> {
    admit_or_probe_committed(conn, key, digest, scope, state, include_body, now)
        .map(AdmissionWrite::finish)
}

pub fn admit_or_probe_committed(
    conn: &Connection,
    key: &Key,
    digest: &str,
    scope: Option<&ScopeIdentity>,
    state: Option<State>,
    include_body: bool,
    now: i64,
) -> rusqlite::Result<AdmissionWrite<VisitResult>> {
    visit(conn, key, digest, scope, state, include_body, Some(now))
}

fn visit(
    conn: &Connection,
    key: &Key,
    digest: &str,
    scope: Option<&ScopeIdentity>,
    state: Option<State>,
    include_body: bool,
    expire_at: Option<i64>,
) -> rusqlite::Result<AdmissionWrite<VisitResult>> {
    let tx = rusqlite::Transaction::new_unchecked(conn, rusqlite::TransactionBehavior::Immediate)?;
    if let Some((admission, reduced)) = existing(&tx, key, digest, scope, include_body, expire_at)?
    {
        // The expiry is kept even when this visit ends in a conflict.
        if reduced {
            tx.commit()?;
            approval_cards::WAKE.notify_one();
        }
        return Ok(AdmissionWrite {
            result: Some((admission, None)),
            new: None,
        });
    }
    let Some(state) = state else {
        return Ok(AdmissionWrite {
            result: None,
            new: None,
        });
    };
    #[cfg(any(test, feature = "test-support"))]
    run_after_ledger_read(&tx);
    let event_id = insert_call(&tx, key, digest, scope, state)?;
    let line = super::store_journal::call(&tx, key, digest, scope)?;
    tx.commit()?;
    Ok(AdmissionWrite {
        result: Some((Admission::New, Some(event_id))),
        new: Some((Some(state), line)),
    })
}

/// Admits a call that will never be dispatched and settles it as not started.
/// One transaction writes both, so no failure or crash leaves an unsettled row
/// that a repeat of the key would wait on. When the key already names a call,
/// its row stays as it is, and the answer is `Repeat` with that row, or
/// `Conflict` if the arguments or the scope differ.
pub fn admit_not_started(
    conn: &Connection,
    key: &Key,
    digest: &str,
    scope: Option<&ScopeIdentity>,
    reason: &str,
    include_body: bool,
    now: i64,
) -> rusqlite::Result<Admission> {
    admit_not_started_committed(conn, key, digest, scope, reason, include_body, now)
        .map(AdmissionWrite::finish)
}

pub fn admit_not_started_committed(
    conn: &Connection,
    key: &Key,
    digest: &str,
    scope: Option<&ScopeIdentity>,
    reason: &str,
    include_body: bool,
    now: i64,
) -> rusqlite::Result<AdmissionWrite<Admission>> {
    let tx = rusqlite::Transaction::new_unchecked(conn, rusqlite::TransactionBehavior::Immediate)?;
    if let Some((admission, reduced)) = existing(&tx, key, digest, scope, include_body, Some(now))?
    {
        if reduced {
            tx.commit()?;
            approval_cards::WAKE.notify_one();
        }
        return Ok(AdmissionWrite {
            result: admission,
            new: None,
        });
    }
    insert_call(&tx, key, digest, scope, State::Prepared)?;
    let row = get(&tx, key)?.ok_or(rusqlite::Error::QueryReturnedNoRows)?;
    let frame = not_started(key, reason);
    settle_row(&tx, &row, &frame, "not_started", Some(reason), now, None)?;
    let line = super::store_journal::call(&tx, key, digest, scope)?;
    tx.commit()?;
    Ok(AdmissionWrite {
        result: Admission::New,
        new: Some((None, line)),
    })
}

/// What admission answers for a key that already names a call, and whether the
/// caller has to commit a write. Expiry comes first, so a
/// replay never returns a payload past its retention.
fn existing(
    conn: &Connection,
    key: &Key,
    digest: &str,
    scope: Option<&ScopeIdentity>,
    include_body: bool,
    expire_at: Option<i64>,
) -> rusqlite::Result<Option<(Admission, bool)>> {
    let Some(mut row) = get(conn, key)? else {
        return Ok(None);
    };
    let reduced = match expire_at {
        Some(now) => reduce_expired_row(conn, &mut row, now)?,
        None => false,
    };
    if row.digest != digest || row.scope.as_ref() != scope {
        return Ok(Some((Admission::Conflict, reduced)));
    }
    if include_body && row.state == State::Settled {
        row.tool_result_source = load_tool_result_source(conn, key)?;
    }
    let marked = approval_cards::mark_recovered(conn, &row)?;
    Ok(Some((Admission::Repeat(row), reduced || marked)))
}

fn insert_call(
    conn: &Connection,
    key: &Key,
    digest: &str,
    scope: Option<&ScopeIdentity>,
    state: State,
) -> rusqlite::Result<String> {
    let event_id = new_event_id();
    conn.execute("INSERT INTO call_ledger (carrier,call_key,digest,state,owner,scope_ref,scope_epoch,custodian,event_id)
        VALUES (?1,?2,?3,?4,?5,?6,?7,CASE WHEN ?5 IS NULL THEN NULL ELSE ?1 END,?8)",
        params![key.carrier,key.call_key,digest,state.as_str(),scope.map(|s| &s.owner),scope.map(|s| &s.scope_ref),scope.map(|s| bind_u64(s.scope_epoch)).transpose()?,event_id])?;
    Ok(event_id)
}

pub(super) fn restore_admission(
    conn: &Connection,
    key: &Key,
    digest: &str,
    scope: Option<&ScopeIdentity>,
    task: Option<&str>,
    approved_event: Option<&str>,
) -> rusqlite::Result<()> {
    if let Some(event) = approved_event {
        // Keep the first held reply and its event id if this is the same call.
        // Normal recovery uses that reply to settle a held call as unknown.
        let matched = conn.execute(
            "UPDATE call_ledger SET
                state=CASE WHEN state IN ('Prepared','Authorized') THEN 'DispatchStarted' ELSE state END,
                task_id=CASE WHEN state IN ('Prepared','Authorized') THEN COALESCE(?4,task_id) ELSE task_id END
             WHERE carrier=?1 AND call_key=?2 AND event_id=?3",
            params![key.carrier, key.call_key, event, task],
        )?;
        if matched != 0 {
            return Ok(());
        }
    }
    // The restored database can hold an earlier incarnation of a reused key.
    // Only the admission after the restored sequence can describe this call.
    conn.prepare_cached("INSERT OR REPLACE INTO call_ledger (carrier,call_key,digest,state,owner,scope_ref,scope_epoch,custodian,event_id,task_id)
        VALUES (?1,?2,?3,'DispatchStarted',?4,?5,?6,CASE WHEN ?4 IS NULL THEN NULL ELSE ?1 END,?7,?8)")?.execute(
        params![key.carrier,key.call_key,digest,scope.map(|s| &s.owner),scope.map(|s| &s.scope_ref),scope.map(|s| bind_u64(s.scope_epoch)).transpose()?,new_event_id(),task])?;
    Ok(())
}

pub fn transition(conn: &Connection, key: &Key, from: State, to: State) -> rusqlite::Result<bool> {
    let changed = conn.execute(
        "UPDATE call_ledger SET state=?3 WHERE carrier=?1 AND call_key=?2 AND state=?4",
        params![key.carrier, key.call_key, to.as_str(), from.as_str()],
    )? == 1;
    if changed {
        crash_point(to);
        aft_base::scope_watch_events::changed(aft_base::scope_watch_events::Source::Held);
    }
    Ok(changed)
}

/// A permission preflight did not dispatch the requested action. Return it to
/// the withdrawable state and retain its held-reply/v1 body before sending that
/// permission-wait reply to the program.
pub fn hold_permission(
    conn: &Connection,
    key: &Key,
    body: &[u8],
    include_structured: bool,
) -> rusqlite::Result<bool> {
    let mut retained: Value = serde_json::from_slice(body)
        .map_err(|error| rusqlite::Error::ToSqlConversionFailure(Box::new(error)))?;
    retained["_aft_include_structured"] = json!(include_structured);
    Ok(conn.execute("UPDATE call_ledger SET state='Prepared',frame_type='Response',frame_body=?3,first_reply_held=1 WHERE carrier=?1 AND call_key=?2 AND state IN ('Prepared','DispatchStarted') AND task_id IS NULL", params![key.carrier,key.call_key,retained.to_string().as_bytes()])? == 1)
}

/// DispatchStarted is the irrevocable start boundary, not native handler entry.
/// End fences installed before this transition refuse the call. Once committed,
/// the call is in flight: a later end must not settle it as not_started or undo
/// its handler. Scope cleanup still kills shell tasks belonging to that scope.
/// The transaction ends here; no authorization lock spans native dispatch.
pub fn begin_approved(conn: &Connection, key: &Key) -> rusqlite::Result<bool> {
    let (changed, journal) = begin_approved_committed(conn, key)?;
    super::store_journal::append(journal);
    Ok(changed)
}

/// Keep the recovery sequence in the dispatch transaction, then append before
/// dispatch and after releasing the shared connection and scope guards.
pub fn begin_approved_committed(
    conn: &Connection,
    key: &Key,
) -> rusqlite::Result<(bool, Option<super::store_journal::CommittedLine>)> {
    let tx = rusqlite::Transaction::new_unchecked(conn, rusqlite::TransactionBehavior::Immediate)?;
    let Some(row) = get(&tx, key)?.filter(|row| row.state == State::Prepared) else {
        return Ok((false, None));
    };
    if let Some(scope) = &row.scope {
        let owner = match scope.owner.as_str() {
            "direct" => subc_protocol::Principal::Direct,
            "unverified" => subc_protocol::Principal::Unverified,
            other => match other.strip_prefix("reserved:") {
                Some(module_id) => subc_protocol::Principal::Reserved {
                    module_id: module_id.into(),
                },
                None => return Err(rusqlite::Error::InvalidQuery),
            },
        };
        let origin = super::access_grants::ScopeKey {
            owner: crate::db::access_grants::owner_key(&owner),
            scope_ref: scope.scope_ref.clone(),
            epoch: scope.scope_epoch,
        };
        if super::access_grants::scope_ended(&tx, &origin)? {
            return Ok((false, None));
        }
    }
    let changed = transition(&tx, key, State::Prepared, State::Authorized)?
        && transition(&tx, key, State::Authorized, State::DispatchStarted)?;
    let journal = if changed {
        super::store_journal::approved(&tx, &row)?
    } else {
        None
    };
    tx.commit()?;
    Ok((changed, journal))
}

/// Retain a task-backed hold before replying. Keep a prior consent hold marker:
/// reason transitions use separate non-terminal entries, not another initial reply.
pub fn hold_running(
    conn: &Connection,
    key: &Key,
    task_id: &str,
    body: &[u8],
    include_structured: bool,
) -> rusqlite::Result<bool> {
    let tx = rusqlite::Transaction::new_unchecked(conn, rusqlite::TransactionBehavior::Immediate)?;
    let row = get(&tx, key)?.ok_or(rusqlite::Error::QueryReturnedNoRows)?;
    let consent = row.frame.as_ref().is_some_and(|frame| {
        serde_json::from_slice::<Value>(&frame.body)
            .is_ok_and(|body| body["held"]["reason"] == "consent")
    });
    if row.state != State::DispatchStarted || row.task_id.as_deref() != Some(task_id) {
        return Err(rusqlite::Error::QueryReturnedNoRows);
    }
    let mut retained: Value = serde_json::from_slice(body)
        .map_err(|error| rusqlite::Error::ToSqlConversionFailure(Box::new(error)))?;
    // Private retention metadata is never sent in the held reply. Remember the
    // original include_structured value so a restarted process knows whether
    // this caller may receive the response's structured data.
    retained["_aft_include_structured"] = json!(include_structured);
    let retained = retained.to_string().into_bytes();
    tx.execute("UPDATE call_ledger SET recovered=1,frame_type='Response',frame_body=?3,first_reply_held=CASE WHEN ?4 THEN first_reply_held ELSE 1 END WHERE carrier=?1 AND call_key=?2", params![key.carrier,key.call_key, if consent { &row.frame.as_ref().unwrap().body } else { &retained }, consent])?;
    tx.commit()?;
    Ok(!consent)
}

fn has_held_reply(row: &Row) -> bool {
    row.frame.as_ref().is_some_and(|frame| {
        serde_json::from_slice::<Value>(&frame.body).is_ok_and(|body| body.get("held").is_some())
    })
}

#[derive(Debug, PartialEq, Eq)]
pub enum HeldReleaseTarget {
    Bash {
        task_id: String,
        watch_available: bool,
        /// The held caller may receive the result's structured data.
        include_structured: bool,
    },
    Watch(String),
    Unsupported,
}

/// A held reply belongs to a carrier and scope, not to the route that delivered
/// it. `scope` is the asking route's, see [`ScopeIdentity::continues`].
pub fn held_release_target(
    conn: &Connection,
    key: &Key,
    scope: &ScopeIdentity,
) -> rusqlite::Result<Option<HeldReleaseTarget>> {
    open_release(conn, key, scope).map(|hold| hold.map(|(_, target)| target))
}

fn open_release(
    conn: &Connection,
    key: &Key,
    scope: &ScopeIdentity,
) -> rusqlite::Result<Option<(Row, HeldReleaseTarget)>> {
    let Some(row) = get(conn, key)? else {
        return Ok(None);
    };
    if row.state == State::Settled
        || !row
            .scope
            .as_ref()
            .is_some_and(|recorded| scope.continues(recorded))
        || row.withdraw_answer.is_some()
    {
        return Ok(None);
    }
    let Some(body) = row
        .frame
        .as_ref()
        .and_then(|frame| serde_json::from_slice::<Value>(&frame.body).ok())
    else {
        return Ok(None);
    };
    if body.get("held").is_none()
        || body["_aft_withdrawn"] == true
        || body["_aft_recovery_notice"] == true
    {
        return Ok(None);
    }
    let first_reply_held = conn.query_row(
        "SELECT first_reply_held FROM call_ledger WHERE carrier=?1 AND call_key=?2",
        params![key.carrier, key.call_key],
        |r| r.get::<_, Option<bool>>(0),
    )?;
    if first_reply_held == Some(false) {
        return Ok(None);
    }
    // Any running hold with a task qualifies here, whether or not it is marked
    // held.yielded. AFT sets held.yielded only for a runner_restart hold; live
    // person and urgent yields finish with a plain result and leave no hold.
    // AFT's own drain hold is not yielded but still passes this check. That is
    // fine: AFT makes drain holds only for code-mode runs and ephemeral scopes,
    // and the release route check (`call_yield::route_refusal`) accepts only a
    // head route with no run owner or run scope, so such a release is refused.
    let target = if row.state == State::DispatchStarted && body["held"]["reason"] == "running" {
        if let Some(task) = &row.task_id {
            HeldReleaseTarget::Bash {
                task_id: task.clone(),
                watch_available: body["_aft_release_watch_available"] == true,
                include_structured: body["_aft_include_structured"] == true,
            }
        } else if let Some(task) = body["_aft_restart_watch"]["params"]["task_id"].as_str() {
            HeldReleaseTarget::Watch(task.to_owned())
        } else {
            HeldReleaseTarget::Unsupported
        }
    } else {
        HeldReleaseTarget::Unsupported
    };
    Ok(Some((row, target)))
}

/// Release a still-open hold. The task's notice obligation, if newly created,
/// is written in the same transaction so neither delivery lane can win alone.
pub fn release_held(
    conn: &Connection,
    key: &Key,
    scope: &ScopeIdentity,
    target: &HeldReleaseTarget,
    frame: &RecordedFrame,
    source: Option<&[u8]>,
    enable_notice: impl FnOnce(&Connection) -> rusqlite::Result<()>,
) -> rusqlite::Result<bool> {
    validate_tool_result_source(frame, source)?;
    let tx = rusqlite::Transaction::new_unchecked(conn, rusqlite::TransactionBehavior::Immediate)?;
    let Some((row, current)) = open_release(&tx, key, scope)? else {
        return Ok(false);
    };
    if &current != target || current == HeldReleaseTarget::Unsupported {
        return Ok(false);
    }
    enable_notice(&tx)?;
    settle_row(&tx, &row, frame, &outcome(frame), None, now_ms(), source)?;
    tx.commit()?;
    settled();
    aft_base::scope_watch_events::changed(aft_base::scope_watch_events::Source::Held);
    Ok(true)
}

pub fn hold_watch(conn: &Connection, key: &Key, body: &[u8]) -> rusqlite::Result<()> {
    write_watch_hold(conn, key, body, true)
}

/// Recovery refreshes the persisted watch hold without sending another first reply.
pub fn refresh_watch_hold(conn: &Connection, key: &Key, body: &[u8]) -> rusqlite::Result<()> {
    write_watch_hold(conn, key, body, false)
}

fn write_watch_hold(
    conn: &Connection,
    key: &Key,
    body: &[u8],
    first_reply: bool,
) -> rusqlite::Result<()> {
    let changed = conn.execute("UPDATE call_ledger SET recovered=1,frame_type='Response',frame_body=?3,first_reply_held=CASE WHEN ?4 THEN 1 ELSE first_reply_held END WHERE carrier=?1 AND call_key=?2 AND state='DispatchStarted'", params![key.carrier, key.call_key, body, first_reply])?;
    if changed != 1 {
        return Err(rusqlite::Error::QueryReturnedNoRows);
    }
    Ok(())
}

pub fn unknown_held_result() -> RecordedFrame {
    unknown_held_result_with_text("")
}

fn unknown_held_result_with_text(text: &str) -> RecordedFrame {
    RecordedFrame {
        ty: FrameType::Response,
        body: serde_json::to_vec(
            &json!({"content":[{"type":"text","text":text}],"isError":true,"errorCode":"outcome_unknown"}),
        )
        .expect("unknown outcome is JSON"),
    }
}

/// The preview must already have the shell output's usual cap and masking.
pub fn unknown_bash_result(
    task_id: &str,
    job_id: Option<&str>,
    output_preview: &str,
) -> RecordedFrame {
    let reason = match job_id {
        Some(job_id) => format!("AFT lost the result of build-server job {job_id}"),
        None => "AFT lost the command's result".to_owned(),
    };
    let mut text = format!("Task {task_id}: outcome unknown ({reason}).\n");
    if !output_preview.is_empty() {
        text.push_str("Output received before that:\n");
        text.push_str(output_preview);
        if !text.ends_with('\n') {
            text.push('\n');
        }
    }
    if aft_base::tool_gate::reply_tool_available("bash_status") {
        text.push_str("Check this task with bash_status before running the command again.");
    } else {
        text.push_str("Check this task before running the command again.");
    }
    unknown_held_result_with_text(&text)
}

pub fn unknown_bash_result_missing_root(task_id: &str) -> RecordedFrame {
    unknown_held_result_with_text(&format!(
        "Task {task_id}: outcome unknown (AFT restarted and this command's project folder no longer exists, so it can't tell whether the command ran)."
    ))
}

pub fn not_started(key: &Key, reason: &str) -> RecordedFrame {
    RecordedFrame { ty: FrameType::Error, body: serde_json::to_vec(&json!({"code":"not_started","message":"call was not started","detail":{"call_key":key.call_key,"reason":reason}})).unwrap() }
}
pub fn not_retained(key: &Key, outcome: &str) -> RecordedFrame {
    RecordedFrame { ty: FrameType::Error, body: serde_json::to_vec(&json!({"code":"result_not_retained","message":"call result is no longer retained","detail":{"call_key":key.call_key,"outcome":outcome}})).unwrap() }
}

/// Outcome is a protocol determination, not a guess from formatted tool text.
pub fn outcome(frame: &RecordedFrame) -> String {
    if frame.ty == FrameType::StreamEnd {
        return "ok".into();
    }
    parsed_outcome(frame.ty, &parse_body(&frame.body))
}

/// A terminal body as the ledger reads it (`Null` when it is not JSON).
fn parse_body(body: &[u8]) -> Value {
    #[cfg(test)]
    BODY_PARSES.with(|parses| parses.set(parses.get() + 1));
    serde_json::from_slice(body).unwrap_or(Value::Null)
}

fn parsed_outcome(ty: FrameType, value: &Value) -> String {
    if ty == FrameType::StreamEnd {
        return "ok".into();
    }
    if ty == FrameType::Error {
        return value["code"].as_str().unwrap_or("unknown").into();
    }
    // Tool responses carry the native Response in structuredContent.
    let response = value.get("structuredContent").unwrap_or(value);
    if response["success"] == true
        || value["isError"] == false
        || (value.get("content").is_some() && value.get("isError").is_none())
    {
        "ok".into()
    } else {
        value["errorCode"]
            .as_str()
            .or_else(|| response["code"].as_str())
            .unwrap_or("unknown")
            .into()
    }
}

/// Untrusted routes deliberately omit structuredContent. Preserve the native
/// error code on the executor before formatting removes that information.
pub fn note_native_outcome(
    conn: &Connection,
    key: &Key,
    response: &crate::protocol::Response,
) -> rusqlite::Result<()> {
    let code = if response.success {
        "ok"
    } else {
        response.data["code"].as_str().unwrap_or("unknown")
    };
    conn.execute("UPDATE call_ledger SET outcome=?3 WHERE carrier=?1 AND call_key=?2 AND state='DispatchStarted'",params![key.carrier,key.call_key,code])?;
    Ok(())
}

pub fn settle(
    conn: &Connection,
    key: &Key,
    frame: &RecordedFrame,
    outcome: &str,
    reason: Option<&str>,
    now: i64,
) -> rusqlite::Result<bool> {
    settle_with_tool_result_source(conn, key, frame, outcome, reason, now, None)
}

/// Settles only the row admitted as `event_id`, for a caller that found the
/// row earlier. Since then it may have been settled and acknowledged, and its
/// key reused by a later call, which must keep running.
pub fn settle_event(
    conn: &Connection,
    key: &Key,
    event_id: &str,
    frame: &RecordedFrame,
    outcome: &str,
    now: i64,
    source: Option<&[u8]>,
) -> rusqlite::Result<bool> {
    settle_matching(conn, key, Some(event_id), frame, outcome, None, now, source)
}

pub fn settle_with_tool_result_source(
    conn: &Connection,
    key: &Key,
    frame: &RecordedFrame,
    outcome: &str,
    reason: Option<&str>,
    now: i64,
    source: Option<&[u8]>,
) -> rusqlite::Result<bool> {
    settle_matching(conn, key, None, frame, outcome, reason, now, source)
}

#[allow(clippy::too_many_arguments)]
fn settle_matching(
    conn: &Connection,
    key: &Key,
    event_id: Option<&str>,
    frame: &RecordedFrame,
    outcome: &str,
    reason: Option<&str>,
    now: i64,
    source: Option<&[u8]>,
) -> rusqlite::Result<bool> {
    validate_tool_result_source(frame, source)?;
    let tx = rusqlite::Transaction::new_unchecked(conn, rusqlite::TransactionBehavior::Immediate)?;
    let Some(row) = get(&tx, key)? else {
        return Ok(false);
    };
    if row.state == State::Settled || event_id.is_some_and(|event_id| row.event_id != event_id) {
        return Ok(false);
    }
    #[cfg(any(test, feature = "test-support"))]
    run_after_ledger_read(&tx);
    settle_row(&tx, &row, frame, outcome, reason, now, source)?;
    tx.commit()?;
    settled();
    aft_base::scope_watch_events::changed(aft_base::scope_watch_events::Source::Held);
    Ok(true)
}

/// Remove a call that was recorded but never started, so its key can be used
/// again. The event id keeps a later call under the same key safe. A stored
/// withdrawal must stay: a resend would otherwise run a call its caller withdrew.
pub fn forget_undispatched(conn: &Connection, key: &Key, event_id: &str) -> rusqlite::Result<bool> {
    let forgotten = conn.execute(
        "DELETE FROM call_ledger WHERE carrier=?1 AND call_key=?2 AND event_id=?3 AND state<>'Settled' AND task_id IS NULL AND withdraw_answer IS NULL",
        params![key.carrier, key.call_key, event_id],
    )? == 1;
    if forgotten {
        aft_base::scope_watch_events::changed(aft_base::scope_watch_events::Source::Held);
    }
    Ok(forgotten)
}

/// A terminal frame with its body already parsed, so settling it under the
/// database lock parses nothing. The tree can be several times the size of the
/// body: build this just before taking the lock, never before queueing.
pub struct ParsedTerminal {
    frame: RecordedFrame,
    body: Value,
}

impl ParsedTerminal {
    pub fn new(frame: RecordedFrame) -> Self {
        let body = parse_body(&frame.body);
        Self { frame, body }
    }

    pub fn frame(&self) -> &RecordedFrame {
        &self.frame
    }

    pub fn outcome(&self) -> String {
        parsed_outcome(self.frame.ty, &self.body)
    }
}

/// Settles a call whose recorded outcome depends on the row. `decide` gets the
/// row read inside the settling transaction (`None` when the key has none) and
/// returns the outcome and the not-started reason. Returns whether this call
/// settled the row, and the decided outcome either way.
pub fn settle_terminal(
    conn: &Connection,
    key: &Key,
    terminal: &mut ParsedTerminal,
    source: Option<&[u8]>,
    now: i64,
    decide: impl FnOnce(Option<&Row>) -> (String, Option<&'static str>),
) -> rusqlite::Result<(bool, String)> {
    validate_tool_result_source(&terminal.frame, source)?;
    let tx = rusqlite::Transaction::new_unchecked(conn, rusqlite::TransactionBehavior::Immediate)?;
    let row = get(&tx, key)?;
    let (outcome, reason) = decide(row.as_ref());
    let Some(row) = row.filter(|row| row.state != State::Settled) else {
        return Ok((false, outcome));
    };
    let body = std::mem::take(&mut terminal.body);
    settle_row_with_body(
        &tx,
        &row,
        &terminal.frame,
        &outcome,
        reason,
        now,
        source,
        Some(body),
        None,
    )?;
    tx.commit()?;
    settled();
    aft_base::scope_watch_events::changed(aft_base::scope_watch_events::Source::Held);
    Ok((true, outcome))
}

fn validate_tool_result_source(
    frame: &RecordedFrame,
    source: Option<&[u8]>,
) -> rusqlite::Result<()> {
    if source.is_some_and(|source| {
        source.is_empty()
            || source.len() >= MAX_TOOL_RESULT_SOURCE_BYTES
            || frame.ty != FrameType::Response
    }) {
        return Err(rusqlite::Error::ToSqlConversionFailure(Box::new(
            std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "tool result source requires a Response and must be nonempty and under 3 MiB",
            ),
        )));
    }
    Ok(())
}

/// Local scope identities retained by calls that have not settled, including held
/// calls without a route or a running shell task. Row errors are returned
/// individually so housekeeping can skip malformed rows without losing peers.
pub fn unsettled_scopes(
    conn: &Connection,
) -> rusqlite::Result<Vec<rusqlite::Result<ScopeIdentity>>> {
    let mut statement = conn.prepare("SELECT DISTINCT owner,scope_ref,scope_epoch FROM call_ledger WHERE carrier NOT GLOB 'remote#*' AND state IN ('Prepared','Authorized','DispatchStarted') AND owner IS NOT NULL AND scope_ref IS NOT NULL AND scope_epoch IS NOT NULL")?;
    let scopes = statement
        .query_map([], |row| {
            Ok(ScopeIdentity {
                owner: row.get(0)?,
                scope_ref: row.get(1)?,
                scope_epoch: read_u64(row, 2)?,
            })
        })?
        .collect();
    Ok(scopes)
}

/// Atomically settle Prepared and Authorized calls as scope-ended.
/// A concurrent approval cannot advance a settled row to DispatchStarted.
/// The remote service applies its own pairing-qualified scope ends.
pub fn end_scope(conn: &Connection, scope: &ScopeIdentity, now: i64) -> rusqlite::Result<Vec<Key>> {
    let tx = rusqlite::Transaction::new_unchecked(conn, rusqlite::TransactionBehavior::Immediate)?;
    let keys = end_scope_in(&tx, scope, now)?;
    tx.commit()?;
    scope_end_committed();
    Ok(keys)
}

/// [`end_scope`] inside the caller's transaction. Call
/// [`scope_end_committed`] once that transaction commits.
pub(crate) fn end_scope_in(
    tx: &Connection,
    scope: &ScopeIdentity,
    now: i64,
) -> rusqlite::Result<Vec<Key>> {
    let keys = {
        let mut statement = tx.prepare("SELECT carrier,call_key FROM call_ledger WHERE owner=?1 AND scope_ref=?2 AND scope_epoch=?3 AND carrier NOT GLOB 'remote#*' AND state IN ('Prepared','Authorized')")?;
        let rows = statement.query_map(
            params![scope.owner, scope.scope_ref, bind_u64(scope.scope_epoch)?],
            |row| {
                Ok(Key {
                    carrier: row.get(0)?,
                    call_key: row.get(1)?,
                })
            },
        )?;
        rows.collect::<rusqlite::Result<Vec<_>>>()?
    };
    for key in &keys {
        if let Some(row) = get(tx, key)? {
            settle_row(
                tx,
                &row,
                &not_started(key, "scope_ended"),
                "not_started",
                Some("scope_ended"),
                now,
                None,
            )?;
        }
    }
    Ok(keys)
}

/// Wakes late-result publishers and held-call watchers after a committed
/// scope-end settlement.
pub(crate) fn scope_end_committed() {
    settled();
    aft_base::scope_watch_events::changed(aft_base::scope_watch_events::Source::Held);
}

/// The ledger's identity for a grant scope. Grant tables key the owner by the
/// principal's JSON form, the ledger by its short id (`direct`,
/// `reserved:<module>`, `unverified`). `None` when the owner is not a
/// principal, in which case the ledger holds no rows for it.
pub fn ledger_scope(key: &super::access_grants::ScopeKey) -> Option<ScopeIdentity> {
    let owner = match serde_json::from_str(&key.owner).ok()? {
        subc_protocol::Principal::Direct => "direct".to_string(),
        subc_protocol::Principal::Reserved { module_id } => format!("reserved:{module_id}"),
        subc_protocol::Principal::Unverified => "unverified".to_string(),
    };
    Some(ScopeIdentity {
        owner,
        scope_ref: key.scope_ref.clone(),
        scope_epoch: key.epoch,
    })
}

/// Settles an unsettled row inside the caller's transaction. A settlement
/// with a `reason` means the call never ran, so its `tool.withdraw` answer
/// follows from that reason alone (see [`never_ran_answer`]: `withdrawn`, or
/// `refused` for a denial, an expired ask or an ended scope). That answer is
/// stored now because the reason is lost once the row expires: expiry
/// rewrites the recorded frame and the late entry, and an unscoped row has no
/// late entry at all. An answer already stored by an earlier withdraw is kept.
fn settle_row(
    conn: &Connection,
    row: &Row,
    frame: &RecordedFrame,
    outcome: &str,
    reason: Option<&str>,
    now: i64,
    tool_result_source: Option<&[u8]>,
) -> rusqlite::Result<()> {
    settle_row_with_body(
        conn,
        row,
        frame,
        outcome,
        reason,
        now,
        tool_result_source,
        None,
        None,
    )
}

/// [`settle_row`] with `body` as the frame's parsed body, when the caller
/// already has it.
#[allow(clippy::too_many_arguments)]
fn settle_row_with_body(
    conn: &Connection,
    row: &Row,
    frame: &RecordedFrame,
    outcome: &str,
    reason: Option<&str>,
    now: i64,
    tool_result_source: Option<&[u8]>,
    body: Option<Value>,
    below_session_bound: Option<&mut BelowSessionBound>,
) -> rusqlite::Result<()> {
    let key = &row.key;
    let tx = conn;
    let mut seq = None;
    let mut entry = None;
    if let Some(scope) = &row.scope {
        let custodian = row
            .custodian
            .as_deref()
            .ok_or(rusqlite::Error::InvalidQuery)?;
        tx.prepare_cached("INSERT INTO call_ledger_ack(custodian,last_seq) VALUES (?1,1) ON CONFLICT(custodian) DO UPDATE SET last_seq=last_seq+1")?.execute([custodian])?;
        seq = Some(
            tx.prepare_cached("SELECT last_seq FROM call_ledger_ack WHERE custodian=?1")?
                .query_row([custodian], |r| read_u64(r, 0))?,
        );
        let mut value = json!({"kind":if reason.is_some() {"not_started"} else {"result"},"owner":scope.owner,"ref":scope.scope_ref,"scope_epoch":scope.scope_epoch,"custodian":custodian,"call_key":key.call_key,"event_id":row.event_id,"settled_at":now,"reduced":outcome == "unknown"});
        if let Some(reason) = reason {
            value["reason"] = json!(reason);
        } else if outcome == "unknown" {
            value["outcome"] = json!(outcome);
        } else {
            value["result"] = body.unwrap_or_else(|| parse_body(&frame.body));
        }
        entry = Some(value.to_string());
    }
    let never_ran_answer = reason.map(|reason| answer_bytes(&never_ran_answer(reason)));
    // Replacing the interim frame must not change whether the first reply was
    // held. Only the original hold write records that fact.
    tx.prepare_cached("UPDATE call_ledger SET state='Settled',frame_type=?3,frame_body=?4,outcome=?5,settled_at=?6,seq=?7,late_entry=?8,withdraw_answer=COALESCE(withdraw_answer,?10),tool_result_source=?11 WHERE carrier=?1 AND call_key=?2 AND state=?9")?.execute(
        params![key.carrier,key.call_key,frame.type_name(),frame.body,outcome,now,seq.map(bind_u64).transpose()?,entry,row.state.as_str(),never_ran_answer,tool_result_source])?;
    if let (Some(custodian), Some(scope)) = (&row.custodian, &row.scope) {
        enforce_retention_bounds_cached(tx, custodian, scope, below_session_bound)?;
    }
    Ok(())
}

/// The withdraw answer of a call that never ran, from its not-started reason.
fn never_ran_answer(reason: &str) -> WithdrawAnswer {
    use cortexkit_role_tool_provider::withdraw::{reasons, RefusalReason};
    match reason {
        reasons::DENIED => WithdrawAnswer::Refused {
            reason: RefusalReason::Denied,
        },
        reasons::EXPIRED => WithdrawAnswer::Refused {
            reason: RefusalReason::Expired,
        },
        reasons::SCOPE_ENDED => WithdrawAnswer::Refused {
            reason: RefusalReason::ScopeEnded,
        },
        _ => WithdrawAnswer::Withdrawn,
    }
}

fn answer_bytes(answer: &WithdrawAnswer) -> Vec<u8> {
    serde_json::to_vec(&answer.encode()).expect("withdraw answers are JSON")
}

/// Expiry drops only the payload. Identity, outcome and any frozen withdrawal
/// answer remain until the entry is acknowledged or dropped.
pub fn reduce_expired(conn: &Connection, key: &Key, now: i64) -> rusqlite::Result<()> {
    if let Some(mut row) = get(conn, key)? {
        reduce_expired_row(conn, &mut row, now)?;
    }
    Ok(())
}

/// [`reduce_expired`] for a row already read in the caller's transaction.
/// Returns whether it wrote the reduction; `row` then matches the stored row.
fn reduce_expired_row(conn: &Connection, row: &mut Row, now: i64) -> rusqlite::Result<bool> {
    if row.state != State::Settled || row.settled_at.is_none_or(|at| at + RETENTION_MS > now) {
        return Ok(false);
    }
    let frame = not_retained(&row.key, row.outcome.as_deref().unwrap_or("unknown"));
    let entry = row
        .late_entry
        .as_deref()
        .map(|entry| -> rusqlite::Result<String> {
            let corrupt = |error: Box<dyn std::error::Error + Send + Sync>| {
                rusqlite::Error::FromSqlConversionFailure(0, rusqlite::types::Type::Text, error)
            };
            let mut value: Value =
                serde_json::from_str(entry).map_err(|error| corrupt(Box::new(error)))?;
            let object = value.as_object_mut().ok_or_else(|| {
                corrupt(Box::new(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "call ledger late entry is not an object",
                )))
            })?;
            object.insert("kind".into(), json!("expired"));
            object.insert("reduced".into(), json!(true));
            object.remove("result");
            object.remove("reason");
            Ok(value.to_string())
        })
        .transpose()?;
    conn.execute("UPDATE call_ledger SET frame_type='Error',frame_body=?3,late_entry=?4,tool_result_source=NULL WHERE carrier=?1 AND call_key=?2", params![row.key.carrier,row.key.call_key,frame.body,entry])?;
    row.frame = Some(frame);
    row.late_entry = entry;
    row.tool_result_source = None;
    Ok(true)
}

/// A SQL LIMIT bounds the work before collecting any rows.
pub fn sweep(conn: &Connection, now: i64) -> rusqlite::Result<usize> {
    sweep_after(conn, now, i64::MIN)
}

/// [`sweep`] over rows settled after `after` only.
fn sweep_after(conn: &Connection, now: i64, after: i64) -> rusqlite::Result<usize> {
    let tx = rusqlite::Transaction::new_unchecked(conn, rusqlite::TransactionBehavior::Immediate)?;
    let mut stmt = tx.prepare("SELECT carrier,call_key,custodian FROM call_ledger WHERE state='Settled' AND settled_at>?3 AND settled_at<=?1 AND (owner IS NULL OR json_extract(late_entry,'$.kind')!='expired') ORDER BY settled_at,carrier,call_key LIMIT ?2")?;
    let keys = stmt
        .query_map(
            params![now - RETENTION_MS, bind_usize(SWEEP_BATCH)?, after],
            |r| {
                Ok((
                    Key {
                        carrier: r.get(0)?,
                        call_key: r.get(1)?,
                    },
                    r.get::<_, Option<String>>(2)?,
                ))
            },
        )?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    drop(stmt);
    let mut delete =
        tx.prepare("DELETE FROM call_ledger WHERE carrier=?1 AND call_key=?2 AND owner IS NULL")?;
    let mut converted = HashSet::new();
    for (key, custodian) in &keys {
        if delete.execute(params![key.carrier, key.call_key])? == 0 {
            reduce_expired(&tx, key, now)?;
            if let Some(custodian) = custodian {
                converted.insert(custodian);
            }
        }
    }
    drop(delete);
    for custodian in converted {
        drop_expired_entries_over_bound(&tx, custodian)?;
    }
    tx.commit()?;
    Ok(keys.len())
}

/// How often the sweep looks at every expired row again (see [`SweptThrough`]).
const FULL_SWEEP_INTERVAL: std::time::Duration = std::time::Duration::from_secs(60 * 60);

/// The settle time up to which this process has swept a database.
///
/// Reduced entries stay in the ledger until their runner acknowledges them, a
/// thousand per custodian, and only the row says that it was reduced. Without
/// this position every sweep would read all of those rows again to find nothing.
/// A row settles at the current time and expires a day later, so new expired
/// rows are always after the position. The hourly full sweep covers a clock
/// that was set back in between.
#[derive(Debug, Default)]
pub(crate) struct SweptThrough(parking_lot::Mutex<Option<(i64, std::time::Instant)>>);

impl SweptThrough {
    /// Where a sweep of rows settled up to `cutoff` starts.
    fn start(&self, cutoff: i64) -> i64 {
        self.0
            .lock()
            .filter(|(through, full)| *through <= cutoff && full.elapsed() < FULL_SWEEP_INTERVAL)
            .map_or(i64::MIN, |(through, _)| through)
    }

    /// Every row settled after `start` and up to `cutoff` is swept.
    fn finish(&self, start: i64, cutoff: i64) {
        let mut position = self.0.lock();
        let full = position
            .filter(|_| start != i64::MIN)
            .map_or_else(std::time::Instant::now, |(_, full)| full);
        *position = Some((cutoff, full));
    }
}

/// Remove every expired row, [`SWEEP_BATCH`] at a time, so the ledger stays
/// bounded however long maintenance didn't run and however many calls were
/// admitted meanwhile. The shared connection is free between two batches.
/// Returns false if `budget` ran out before the last batch.
pub(crate) fn sweep_backlog(
    db: &super::DbMutex,
    now: i64,
    budget: std::time::Duration,
    wait: std::time::Duration,
) -> Result<bool, super::MaintenanceWriteError> {
    let deadline = std::time::Instant::now() + budget;
    let cutoff = now - RETENTION_MS;
    let start = db.ledger_swept().start(cutoff);
    loop {
        let swept =
            super::patient_maintenance_write(db, wait, |conn| sweep_after(conn, now, start))?;
        if swept < SWEEP_BATCH {
            db.ledger_swept().finish(start, cutoff);
            return Ok(true);
        }
        if std::time::Instant::now() >= deadline {
            return Ok(false);
        }
        std::thread::sleep(super::MAINTENANCE_STEP_PAUSE);
    }
}

/// Before schema 29, a scoped result went to the scope owner instead of its
/// carrier. Remove those tombstones only after expiry has discarded their
/// payload, and leave any parent whose deletion would cascade to an update.
fn drop_expired_legacy_custody(conn: &Connection) -> rusqlite::Result<usize> {
    conn.execute(
        "DELETE FROM call_ledger WHERE rowid IN (
            SELECT ledger.rowid FROM call_ledger AS ledger
            WHERE ledger.state='Settled' AND ledger.custodian<>ledger.carrier
              AND ledger.frame_type='Error'
              AND CASE WHEN json_valid(ledger.late_entry)
                       THEN json_extract(ledger.late_entry,'$.kind')='expired' END
              AND NOT EXISTS (SELECT 1 FROM call_ledger_updates AS updates
                  WHERE updates.carrier=ledger.carrier AND updates.call_key=ledger.call_key)
            LIMIT ?1
        )",
        [SWEEP_BATCH as i64],
    )
}

pub fn drop_entry(conn: &Connection, key: &Key) -> rusqlite::Result<bool> {
    Ok(conn.execute(
        "DELETE FROM call_ledger WHERE carrier=?1 AND call_key=?2 AND state='Settled'",
        params![key.carrier, key.call_key],
    )? == 1)
}
pub fn ack(conn: &Connection, custodian: &str, through: u64) -> rusqlite::Result<usize> {
    let tx = conn.unchecked_transaction()?;
    let through = bind_u64(through)?;
    tx.execute(
        "UPDATE call_ledger_ack SET through_seq=MAX(through_seq,?2) WHERE custodian=?1",
        params![custodian, through],
    )?;
    let deleted = tx.execute(
        "DELETE FROM call_ledger WHERE custodian=?1 AND seq<=?2",
        params![custodian, through],
    )?;
    let updates = tx.execute("UPDATE call_ledger_updates SET entry=NULL WHERE custodian=?1 AND seq<=?2 AND entry IS NOT NULL", params![custodian,through])?;
    tx.commit()?;
    Ok(deleted + updates)
}

/// Keeps the tool-provider contract's bound on unacked results after a new one
/// settled in `scope`: at most [`UNACKED_RESULTS_MAX`] of that session stay, and
/// the oldest rows go first, as an ack would remove them. Another session's
/// results don't count. Its runner may be unable to ack them, because one ack
/// covers all sessions of a custodian up to a position, and a single long call
/// holds that position back. Without its result, such a call would wait forever.
///
/// So the ledger can grow far beyond one session's bound. Past the custodian's
/// newest [`PAYLOADS_KEPT_MAX`] numbers, a result keeps only its outcome, which
/// still ends the call. Held-update payloads are cleared beyond
/// [`UNACKED_RESULTS_MAX`].
///
/// Every settle and held update runs this in its own transaction. Its cost must
/// not follow the size of the stored results, since a late entry can carry a
/// whole tool result: below the bounds it reads only indexes.
fn enforce_retention_bounds(
    conn: &Connection,
    custodian: &str,
    scope: &ScopeIdentity,
) -> rusqlite::Result<()> {
    enforce_retention_bounds_cached(conn, custodian, scope, None)
}

type BelowSessionBound = HashMap<String, HashSet<String>>;

fn enforce_retention_bounds_cached(
    conn: &Connection,
    custodian: &str,
    scope: &ScopeIdentity,
    below_session_bound: Option<&mut BelowSessionBound>,
) -> rusqlite::Result<()> {
    if !below_session_bound
        .as_ref()
        .and_then(|sessions| sessions.get(custodian))
        .is_some_and(|sessions| sessions.contains(&scope.scope_ref))
    {
        let over_session_bound = conn
            .prepare_cached(
                "SELECT 1 FROM call_ledger WHERE custodian=?1 AND scope_ref=?2 LIMIT 1 OFFSET ?3",
            )?
            .query_row(
                params![custodian, scope.scope_ref, UNACKED_RESULTS_MAX as i64],
                |_| Ok(()),
            )
            .optional()?
            .is_some();
        if over_session_bound {
            drop_session_results_over_bound(conn, custodian, scope)?;
        } else if let Some(sessions) = below_session_bound {
            // Recovery changes existing rows and can delete them, so a session
            // below the row limit cannot cross it within this transaction.
            sessions
                .entry(custodian.to_owned())
                .or_default()
                .insert(scope.scope_ref.clone());
        }
    }
    reduce_old_payloads(conn, custodian, PAYLOADS_KEPT_MAX)?;
    let over_update_bound = conn
        .prepare_cached("SELECT 1 FROM call_ledger_updates WHERE custodian=?1 LIMIT 1 OFFSET ?2")?
        .query_row(params![custodian, UNACKED_RESULTS_MAX as i64], |_| Ok(()))
        .optional()?
        .is_some();
    if over_update_bound {
        conn.execute("UPDATE call_ledger_updates SET entry=NULL WHERE rowid IN (SELECT rowid FROM call_ledger_updates WHERE custodian=?1 AND entry IS NOT NULL ORDER BY seq DESC LIMIT -1 OFFSET ?2)", params![custodian,UNACKED_RESULTS_MAX as i64])?;
    }
    Ok(())
}

/// Reduces the results that just moved past the custodian's newest `kept`
/// numbers. Every settle and every held update takes the next number and then
/// calls this, so each result passes the bound in one of these calls. The window
/// behind the bound also catches the numbers of calls that failed in between.
fn reduce_old_payloads(conn: &Connection, custodian: &str, kept: usize) -> rusqlite::Result<()> {
    const WINDOW: i64 = 64;
    let mut stmt = conn.prepare_cached(
        "WITH bound(seq) AS (SELECT last_seq - ?2 FROM call_ledger_ack WHERE custodian=?1)
         SELECT carrier,call_key FROM call_ledger, bound
         WHERE custodian=?1 AND call_ledger.seq > bound.seq - ?3 AND call_ledger.seq <= bound.seq
         AND frame_type IS NOT 'Error'",
    )?;
    let keys = stmt
        .query_map(params![custodian, bind_usize(kept)?, WINDOW], |row| {
            Ok(Key {
                carrier: row.get(0)?,
                call_key: row.get(1)?,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    for key in keys {
        // A reduced row has an `Error` frame, and a real error is small.
        if let Some(row) = get(conn, &key)? {
            reduce_payload(conn, &row)?;
        }
    }
    Ok(())
}

fn drop_expired_entries_over_bound(conn: &Connection, custodian: &str) -> rusqlite::Result<()> {
    // Only Error rows can be expired, so this never reads a large result body.
    conn.execute(
        "DELETE FROM call_ledger WHERE rowid IN (
             SELECT rowid FROM call_ledger WHERE custodian=?1
             AND CASE WHEN frame_type='Error' THEN json_extract(late_entry,'$.kind')='expired' END
             ORDER BY seq DESC LIMIT -1 OFFSET ?2
         )",
        params![custodian, bind_usize(EXPIRED_ENTRIES_MAX)?],
    )?;
    Ok(())
}

/// Deletes the session's unacked results past the newest
/// [`UNACKED_RESULTS_MAX`]. Only a row with an `Error` frame can hold an
/// `expired` entry, because [`reduce_expired`] writes that frame and that kind in
/// one update, so no other entry is read. An expired entry has its own bound
/// ([`drop_expired_entries_over_bound`]), and an `Error` entry whose kind is
/// missing counts against neither.
fn drop_session_results_over_bound(
    conn: &Connection,
    custodian: &str,
    scope: &ScopeIdentity,
) -> rusqlite::Result<()> {
    let over_bound = {
        let mut stmt = conn.prepare(
            "SELECT rowid FROM call_ledger
             WHERE custodian=?1 AND scope_ref=?2 AND owner=?3 AND late_entry IS NOT NULL
             AND CASE WHEN frame_type='Error'
                 THEN json_extract(late_entry,'$.kind')!='expired' ELSE 1 END
             ORDER BY seq DESC LIMIT -1 OFFSET ?4",
        )?;
        let rows = stmt.query_map(
            params![
                custodian,
                scope.scope_ref,
                scope.owner,
                bind_usize(UNACKED_RESULTS_MAX)?
            ],
            |row| row.get::<_, i64>(0),
        )?;
        rows.collect::<rusqlite::Result<Vec<_>>>()?
    };
    if over_bound.is_empty() {
        return Ok(());
    }
    // The caller of a dropped result may still wait for it.
    log::warn!(
        "late results: dropped {} unacknowledged result(s) of session {} for {custodian}: more than {UNACKED_RESULTS_MAX} were waiting",
        over_bound.len(),
        scope.scope_ref
    );
    let mut delete = conn.prepare("DELETE FROM call_ledger WHERE rowid=?1")?;
    for rowid in over_bound {
        delete.execute([rowid])?;
    }
    Ok(())
}

fn parse_entry(entry: &str) -> rusqlite::Result<Value> {
    let corrupt = |error: Box<dyn std::error::Error + Send + Sync>| {
        rusqlite::Error::FromSqlConversionFailure(0, rusqlite::types::Type::Text, error)
    };
    let value: Value = serde_json::from_str(entry).map_err(|error| corrupt(Box::new(error)))?;
    if !value.is_object() {
        return Err(corrupt(Box::new(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "call ledger late entry is not an object",
        ))));
    }
    Ok(value)
}

/// Keeps only the outcome of a settled row whose result is too large for one
/// reply frame (the `max_body` bound of [`withdraw`] and [`late_results`]),
/// so later replays, withdraw answers and late entries all agree that the
/// result is gone. Returns the kept outcome.
fn reduce_payload(conn: &Connection, row: &Row) -> rusqlite::Result<String> {
    let outcome = row.outcome.clone().unwrap_or_else(|| "unknown".into());
    let frame = not_retained(&row.key, &outcome);
    let entry = row
        .late_entry
        .as_deref()
        .map(|entry| -> rusqlite::Result<String> {
            let mut value = parse_entry(entry)?;
            let object = value.as_object_mut().expect("parse_entry returns objects");
            if object.remove("result").is_some() {
                object.insert("reduced".into(), json!(true));
                object.insert("outcome".into(), json!(outcome));
            }
            Ok(value.to_string())
        })
        .transpose()?;
    conn.execute(
        "UPDATE call_ledger SET frame_type='Error',frame_body=?3,late_entry=?4,tool_result_source=NULL WHERE carrier=?1 AND call_key=?2",
        params![row.key.carrier, row.key.call_key, frame.body, entry],
    )?;
    Ok(outcome)
}

/// What a `tool.withdraw` found under one `(carrier, call_key)`.
#[derive(Debug, PartialEq, Eq)]
pub enum Withdrawal {
    /// No record has that key.
    UnknownCall,
    /// The record is under another scope than the caller's route stamp.
    NotPermitted,
    /// The answer frozen on the record, as reply body bytes.
    Answer {
        body: Vec<u8>,
        /// The shell task to kill. Set while the call is running with a
        /// linked task: `body` is then NOT stored yet. The caller stores it
        /// with [`freeze_withdraw_answer`] once the kill has landed, so a
        /// withdraw whose kill failed leaves no answer behind and a retry
        /// tries the kill again.
        kill_task: Option<String>,
        /// This withdraw settled a held call that never dispatched, so its
        /// held request must now end with `not_started`.
        held_withdrawn: bool,
    },
}

/// Answers `tool.withdraw` from the record, in one conditional transaction.
///
/// The first withdraw computes the answer from the settlement table and
/// stores its bytes; every later withdraw by any permitted caller returns
/// those bytes, whatever expiry later does to the row. The one exception is a
/// running call with a linked shell task: its answer is returned with the task
/// to kill and stored only by [`freeze_withdraw_answer`] after the kill. A
/// held call that has not dispatched is settled `not_started` with reason
/// `withdrawn` here, so the admission step that would dispatch it finds the
/// row settled and stops.
/// `max_body` bounds the answer: a completed answer sheds optional display
/// data first. If it still does not fit, the answer and row keep only the outcome.
pub fn withdraw(
    conn: &Connection,
    key: &Key,
    stamp: Option<&ScopeIdentity>,
    now: i64,
    max_body: usize,
) -> rusqlite::Result<Withdrawal> {
    withdraw_with_waiter(conn, key, stamp, now, max_body, None, false)
        .map(|(withdrawal, _)| withdrawal)
}

/// A call that still waits for its turn in its step, so it has no row yet.
#[derive(Clone, Copy, Debug)]
pub struct WaitingCall<'a> {
    pub digest: &'a str,
    pub scope: Option<&'a ScopeIdentity>,
}

/// A pending step has not entered durable admission. Claim its key and settle
/// the same way as a prepared call, in one transaction. The new row keeps the
/// scope the call was made under, which can be older than `stamp`. If a durable
/// row already owns the key, its scope and outcome still govern withdrawal.
/// Either way, [`ScopeIdentity::may_withdraw`] decides whether `stamp` may.
pub fn withdraw_with_waiter(
    conn: &Connection,
    key: &Key,
    stamp: Option<&ScopeIdentity>,
    now: i64,
    max_body: usize,
    waiter: Option<WaitingCall<'_>>,
    person_stopped: bool,
) -> rusqlite::Result<(Withdrawal, bool)> {
    let tx = rusqlite::Transaction::new_unchecked(conn, rusqlite::TransactionBehavior::Immediate)?;
    reduce_expired(&tx, key, now)?;
    let (row, inserted) = match (get(&tx, key)?, waiter) {
        (None, Some(waiter)) => {
            if !ScopeIdentity::may_withdraw(stamp, waiter.scope) {
                tx.commit()?;
                return Ok((Withdrawal::NotPermitted, false));
            }
            insert_call(&tx, key, waiter.digest, waiter.scope, State::Prepared)?;
            (get(&tx, key)?, true)
        }
        (row, _) => (row, false),
    };
    // Expiry is committed even when nothing else changes, as at admission.
    let Some(row) = row else {
        tx.commit()?;
        return Ok((Withdrawal::UnknownCall, false));
    };
    if !ScopeIdentity::may_withdraw(stamp, row.scope.as_ref()) {
        tx.commit()?;
        return Ok((Withdrawal::NotPermitted, false));
    }
    if let Some(mut body) = row.withdraw_answer.clone() {
        if body.len() > max_body {
            if let Some(without_display) = compact_withdraw_answer(&body, max_body) {
                body = without_display;
            }
        }
        let marked = approval_cards::mark_recovered(&tx, &row)?;
        tx.commit()?;
        approval_cards::wake_if(marked);
        return Ok((
            Withdrawal::Answer {
                body,
                kill_task: None,
                held_withdrawn: false,
            },
            false,
        ));
    }
    let mut kill_task = None;
    let mut held_withdrawn = false;
    let mut marked = false;
    let answer = match row.state {
        State::Prepared | State::Authorized => {
            settle_row(
                &tx,
                &row,
                &not_started(key, WITHDRAWN_REASON),
                "not_started",
                Some(WITHDRAWN_REASON),
                now,
                None,
            )?;
            marked = approval_cards::mark(&tx, key, &row.event_id, person_stopped)?;
            held_withdrawn = true;
            WithdrawAnswer::Withdrawn
        }
        State::DispatchStarted => {
            kill_task = row.task_id.clone();
            if has_held_reply(&row) {
                let mut held: Value = serde_json::from_slice(&row.frame.as_ref().unwrap().body)
                    .map_err(|error| rusqlite::Error::ToSqlConversionFailure(Box::new(error)))?;
                // Record loss of the result consumer before the task's kill
                // can publish a terminal state. Keep kill retries independent
                // of the answer that is frozen only after the kill succeeds.
                held["_aft_withdrawn"] = json!(true);
                tx.execute(
                    "UPDATE call_ledger SET frame_body=?3 WHERE carrier=?1 AND call_key=?2",
                    params![key.carrier, key.call_key, held.to_string().into_bytes()],
                )?;
            }
            WithdrawAnswer::AlreadyStarted {
                outcome: StartedOutcome::Unknown,
            }
        }
        State::Settled => {
            let mut answer = settled_answer(&row);
            if answer_bytes(&answer).len() > max_body {
                if let WithdrawAnswer::Completed {
                    result: CompletedResult::Retained(result),
                } = &mut answer
                {
                    aft_base::protocol::remove_harness_display(result);
                }
            }
            if answer_bytes(&answer).len() > max_body {
                WithdrawAnswer::Completed {
                    result: CompletedResult::OutcomeOnly(reduce_payload(&tx, &row)?),
                }
            } else {
                answer
            }
        }
    };
    let body = answer_bytes(&answer);
    if kill_task.is_none() {
        tx.execute(
            "UPDATE call_ledger SET withdraw_answer=?3 WHERE carrier=?1 AND call_key=?2",
            params![key.carrier, key.call_key, body],
        )?;
    }
    tx.commit()?;
    approval_cards::wake_if(marked);
    if held_withdrawn {
        settled();
    }
    Ok((
        Withdrawal::Answer {
            body,
            kill_task,
            held_withdrawn,
        },
        inserted,
    ))
}

/// Stores the answer of a withdraw whose kill landed, unless another withdraw
/// stored one first, and returns the stored answer. A row that is gone (acked
/// or dropped meanwhile) keeps nothing, and `body` is returned as is.
pub fn freeze_withdraw_answer(
    conn: &Connection,
    key: &Key,
    body: &[u8],
) -> rusqlite::Result<Vec<u8>> {
    let tx = rusqlite::Transaction::new_unchecked(conn, rusqlite::TransactionBehavior::Immediate)?;
    tx.execute(
        "UPDATE call_ledger SET withdraw_answer=COALESCE(withdraw_answer,?3) WHERE carrier=?1 AND call_key=?2",
        params![key.carrier, key.call_key, body],
    )?;
    let stored = get(&tx, key)?
        .and_then(|row| row.withdraw_answer)
        .unwrap_or_else(|| body.to_vec());
    tx.commit()?;
    Ok(stored)
}

/// The `tool.withdraw` answer for a row that has already settled and has no
/// stored answer yet. `completed` is answered only when AFT recorded the
/// call's terminal frame; a row whose end was never observed is
/// `already_started` with outcome `unknown`.
fn settled_answer(row: &Row) -> WithdrawAnswer {
    let outcome = row.outcome.as_deref().unwrap_or("unknown");
    let Some(frame) = &row.frame else {
        return WithdrawAnswer::AlreadyStarted {
            outcome: StartedOutcome::Unknown,
        };
    };
    let body: Value = serde_json::from_slice(&frame.body).unwrap_or(Value::Null);
    if frame.ty == FrameType::Error {
        match body["code"].as_str() {
            Some("not_started") => {
                return never_ran_answer(body["detail"]["reason"].as_str().unwrap_or(""))
            }
            Some("result_not_retained") => {
                return match outcome {
                    "unknown" => WithdrawAnswer::AlreadyStarted {
                        outcome: StartedOutcome::Unknown,
                    },
                    "not_started" => WithdrawAnswer::Withdrawn,
                    outcome => WithdrawAnswer::Completed {
                        result: CompletedResult::OutcomeOnly(outcome.into()),
                    },
                }
            }
            _ => {}
        }
    }
    WithdrawAnswer::Completed {
        result: CompletedResult::Retained(body),
    }
}

fn compact_withdraw_answer(body: &[u8], max_body: usize) -> Option<Vec<u8>> {
    let mut answer: Value = serde_json::from_slice(body).ok()?;
    if !aft_base::protocol::remove_harness_display(answer.get_mut("result")?) {
        return None;
    }
    let compact = serde_json::to_vec(&answer).ok()?;
    (compact.len() <= max_body).then_some(compact)
}

fn head_seq(conn: &Connection, custodian: &str) -> rusqlite::Result<u64> {
    Ok(conn
        .query_row(
            "SELECT last_seq FROM call_ledger_ack WHERE custodian=?1",
            [custodian],
            |r| read_u64(r, 0),
        )
        .optional()?
        .unwrap_or(0))
}

/// Serves one `late_results` page to `custodian`, as reply body bytes, or the
/// cursor refusal.
///
/// Entries come oldest first after `since`. The page stops before the entry
/// that would push the encoded reply past `max_body` and says `more: true`;
/// an entry that would overflow `max_body` on its own sheds optional display
/// data first, then if it still would not fit is reduced to its
/// outcome, and its row with it, before it is served. An entry past the
/// retention period is turned into an `expired` entry in place first, and
/// [`EXPIRED_ENTRIES_MAX`] is applied afterwards. At most [`LATE_RESULTS_PAGE_MAX`] rows are read.
pub fn late_results(
    conn: &Connection,
    custodian: &str,
    incarnation: &str,
    since: Option<&Cursor>,
    limit: Option<u32>,
    now: i64,
    max_body: usize,
) -> rusqlite::Result<Result<Vec<u8>, ErrorBody>> {
    late_results_for_consumer(
        conn,
        custodian,
        incarnation,
        since,
        limit,
        now,
        max_body,
        true,
    )
}

#[allow(clippy::too_many_arguments)]
pub fn late_results_for_consumer(
    conn: &Connection,
    custodian: &str,
    incarnation: &str,
    since: Option<&Cursor>,
    limit: Option<u32>,
    now: i64,
    max_body: usize,
    held_updates: bool,
) -> rusqlite::Result<Result<Vec<u8>, ErrorBody>> {
    let tx = rusqlite::Transaction::new_unchecked(conn, rusqlite::TransactionBehavior::Immediate)?;
    let head = head_seq(&tx, custodian)?;
    if let Err(error) = check_since(incarnation, head, since) {
        return Ok(Err(error));
    }
    let since_seq = since.map_or(0, |cursor| cursor.seq);
    let cap = limit
        .unwrap_or(LATE_RESULTS_PAGE_MAX)
        .min(LATE_RESULTS_PAGE_MAX) as usize;
    let rows = {
        let mut stmt = tx.prepare(
            "SELECT carrier,call_key,seq,0 FROM call_ledger
             WHERE custodian=?1 AND seq>?2 AND late_entry IS NOT NULL
             UNION ALL SELECT carrier,call_key,seq,1 FROM call_ledger_updates
             WHERE ?4 AND custodian=?1 AND seq>?2 AND entry IS NOT NULL ORDER BY seq LIMIT ?3",
        )?;
        let rows = stmt
            .query_map(
                params![
                    custodian,
                    bind_u64(since_seq)?,
                    bind_usize(cap)? + 1,
                    held_updates
                ],
                |r| {
                    Ok((
                        Key {
                            carrier: r.get(0)?,
                            call_key: r.get(1)?,
                        },
                        read_u64(r, 2)?,
                        r.get::<_, bool>(3)?,
                    ))
                },
            )?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        rows
    };
    // Bodies are read one row at a time, so a page that stops at `max_body`
    // never loads the rows after it.
    let read_entry = |key: &Key| -> rusqlite::Result<Option<(Value, Option<i64>)>> {
        tx.prepare_cached(
            "SELECT late_entry,settled_at FROM call_ledger WHERE carrier=?1 AND call_key=?2",
        )?
        .query_row(params![key.carrier, key.call_key], |row| {
            Ok((row.get::<_, Option<String>>(0)?, row.get(1)?))
        })
        .optional()?
        .map(|(entry, settled_at)| {
            Ok((parse_entry(entry.as_deref().unwrap_or("null"))?, settled_at))
        })
        .transpose()
    };
    // The largest wrapper a page can have: the longest seq and `false`.
    let overhead = serde_json::to_vec(&json!({
        "entries": [],
        "cursor": {"provider_incarnation": incarnation, "seq": u64::MAX},
        "more": false,
    }))
    .expect("late results reply is JSON")
    .len();
    let mut more = rows.len() > cap;
    let mut last = since_seq;
    // The page's entries as JSON, separated by commas.
    let mut entries: Vec<u8> = Vec::new();
    let mut converted = false;
    let mut marked = false;
    for (key, seq, update) in rows.into_iter().take(cap) {
        if update {
            let (raw, effective_at): (String, i64) = tx
                .prepare_cached("SELECT entry,settled_at FROM call_ledger_updates WHERE carrier=?1 AND call_key=?2 AND seq=?3")?
                .query_row(params![key.carrier,key.call_key,bind_u64(seq)?], |row| Ok((row.get(0)?,row.get(1)?)))?;
            let update: cortexkit_role_tool_provider::late_results::LateEntry =
                serde_json::from_str(&raw)
                    .map_err(|error| rusqlite::Error::ToSqlConversionFailure(Box::new(error)))?;
            update
                .validate()
                .map_err(|error| rusqlite::Error::ToSqlConversionFailure(Box::new(error)))?;
            let entry = serde_json::to_value(update).expect("validated held update is JSON");
            let encoded = serde_json::to_vec(&entry).expect("held entry is JSON");
            if effective_at.saturating_add(RETENTION_MS) <= now
                || overhead + encoded.len() > max_body
            {
                tx.execute("UPDATE call_ledger_updates SET entry=NULL WHERE carrier=?1 AND call_key=?2 AND seq=?3", params![key.carrier,key.call_key,bind_u64(seq)?])?;
                last = seq;
                continue;
            }
            if !append_entry(&mut entries, &encoded, max_body.saturating_sub(overhead)) {
                more = true;
                break;
            }
            last = seq;
            continue;
        }
        let Some((mut entry, settled_at)) = read_entry(&key)? else {
            continue;
        };
        let due = settled_at.is_some_and(|at| at + RETENTION_MS <= now);
        if due && entry["kind"] != "expired" {
            reduce_expired(&tx, &key, now)?;
            converted = true;
            entry = read_entry(&key)?
                .expect("the row read above still exists")
                .0;
        }
        let mut encoded = serde_json::to_vec(&entry).expect("entry is JSON");
        if overhead + encoded.len() > max_body
            && entry
                .get_mut("result")
                .is_some_and(aft_base::protocol::remove_harness_display)
        {
            // A card is optional and may fit on a later page with a larger
            // budget. Keep the durable entry; omit it just from this page.
            encoded = serde_json::to_vec(&entry).expect("entry is JSON without harness display");
        }
        if overhead + encoded.len() > max_body {
            let row = get(&tx, &key)?.expect("the row read above still exists");
            reduce_payload(&tx, &row)?;
            entry = read_entry(&key)?
                .expect("the row read above still exists")
                .0;
            encoded = serde_json::to_vec(&entry).expect("entry is JSON");
        }
        if !append_entry(&mut entries, &encoded, max_body.saturating_sub(overhead)) {
            more = true;
            break;
        }
        marked |= approval_cards::mark_page_entry(&tx, &key, &entry)?;
        last = seq;
    }
    // Finish the page before trimming so retention cannot remove a row while
    // the page is still reading it or move its cursor back.
    if converted {
        drop_expired_entries_over_bound(&tx, custodian)?;
    }
    tx.commit()?;
    approval_cards::wake_if(marked);
    let mut reply = serde_json::to_string(&json!({
        "entries": [],
        "cursor": {"provider_incarnation": incarnation, "seq": last},
        "more": more,
    }))
    .expect("late results reply is JSON")
    .into_bytes();
    // Put the encoded entries in without encoding them a second time. A quote
    // inside a JSON string is escaped, so only the member itself matches.
    let member = br#""entries":["#;
    let at = reply
        .windows(member.len())
        .position(|window| window == member)
        .expect("the reply has an entries member")
        + member.len();
    reply.splice(at..at, entries);
    Ok(Ok(reply))
}

/// Adds one encoded entry to a page's comma-separated entries, or returns
/// `false` when the entries would then take more than `limit` bytes.
fn append_entry(entries: &mut Vec<u8>, encoded: &[u8], limit: usize) -> bool {
    let comma = usize::from(!entries.is_empty());
    if entries.len() + comma + encoded.len() > limit {
        return false;
    }
    if comma == 1 {
        entries.push(b',');
    }
    entries.extend_from_slice(encoded);
    true
}

/// `late_results.ack {through}` for `custodian`: refuses a cursor from another
/// incarnation or past the log, otherwise deletes every entry through it.
pub fn ack_through(
    conn: &Connection,
    custodian: &str,
    incarnation: &str,
    through: &Cursor,
) -> rusqlite::Result<Result<usize, ErrorBody>> {
    let head = head_seq(conn, custodian)?;
    if let Err(error) = check_since(incarnation, head, Some(through)) {
        return Ok(Err(error));
    }
    ack(conn, custodian, through.seq).map(Ok)
}

/// Whether this process admits keyed tool-provider calls and therefore owns
/// restart recovery of the call ledger. Only the subc module admits ledger
/// rows; standalone sessions and CLI commands share the same aft.db but never
/// write a row, so they must not settle the module's in-flight calls. Unit
/// tests run as a provider so their direct ledger fixtures keep recovering.
static LEDGER_PROVIDER_PROCESS: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(cfg!(test));

/// Marks this process as the call ledger's provider. The subc module calls it
/// before it can open a database, so its first pool runs restart recovery.
pub fn mark_provider_process() {
    LEDGER_PROVIDER_PROCESS.store(true, std::sync::atomic::Ordering::SeqCst);
}

pub(super) fn is_provider_process() -> bool {
    #[cfg(any(test, feature = "test-support"))]
    if let Some(provider) = PROVIDER_FOR_TEST.with(std::cell::Cell::get) {
        return provider;
    }
    LEDGER_PROVIDER_PROCESS.load(std::sync::atomic::Ordering::SeqCst)
}

#[cfg(any(test, feature = "test-support"))]
thread_local! {
    pub(super) static PROVIDER_FOR_TEST: std::cell::Cell<Option<bool>> = const { std::cell::Cell::new(None) };
}

#[cfg(feature = "test-support")]
pub fn with_provider_for_test<T>(run: impl FnOnce() -> T) -> T {
    struct Reset(Option<bool>);
    impl Drop for Reset {
        fn drop(&mut self) {
            PROVIDER_FOR_TEST.set(self.0);
        }
    }
    let _reset = Reset(PROVIDER_FOR_TEST.replace(Some(true)));
    run()
}

/// Called once when a process installs its database, before admitting calls.
/// A dispatch with a durable task is observed, never re-sent.
///
/// Recovery settles every unsettled row in the file. Rows record no owning
/// process, so this is correct only while one module process owns a given
/// aft.db's call ledger: a second module sharing the file would have its
/// in-flight calls settled here as not_started or unknown. A change that lets
/// two modules share one storage root must first add an owner column and limit
/// recovery to rows whose owner is gone. Processes that never admit calls skip
/// recovery entirely (see [`recover_pool_once`]).
pub fn recover(conn: &Connection) -> rusqlite::Result<()> {
    recover_in_batches(conn, 2_000)
}

fn recover_in_batches(conn: &Connection, batch_size: usize) -> rusqlite::Result<()> {
    let mut stmt =
        conn.prepare("SELECT carrier,call_key FROM call_ledger WHERE state!='Settled'")?;
    let keys = stmt
        .query_map([], |r| {
            Ok(Key {
                carrier: r.get(0)?,
                call_key: r.get(1)?,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    for batch in keys.chunks(batch_size) {
        // A crash rolls back at most one batch; committed settlements are no
        // longer among the unsettled rows at the next start.
        let tx =
            rusqlite::Transaction::new_unchecked(conn, rusqlite::TransactionBehavior::Immediate)?;
        let mut below_session_bound = BelowSessionBound::new();
        let mut changed = false;
        for key in batch {
            changed |= recover_call(&tx, key, &mut below_session_bound)?;
        }
        tx.commit()?;
        if changed {
            settled();
            aft_base::scope_watch_events::changed(aft_base::scope_watch_events::Source::Held);
        }
    }
    // Clean up only entries that were already reduced, before the normal sweep
    // can turn any remaining legacy results into expired entries.
    while drop_expired_legacy_custody(conn)? == SWEEP_BATCH {}
    while sweep(conn, now_ms())? == SWEEP_BATCH {}
    Ok(())
}

fn recover_call(
    conn: &Connection,
    key: &Key,
    below_session_bound: &mut BelowSessionBound,
) -> rusqlite::Result<bool> {
    #[cfg(any(test, feature = "test-support"))]
    run_before_recovery_read(conn, key);
    let Some(row) = get(conn, key)?.filter(|row| row.state != State::Settled) else {
        return Ok(false);
    };
    if row.frame.as_ref().is_some_and(|frame| {
        serde_json::from_slice::<Value>(&frame.body)
            .is_ok_and(|body| body.get("_aft_restart_watch").is_some())
    }) {
        // The watched task belongs to a different call. Its saved wait is
        // resumed separately by the service; this recovery pass skips it.
        return Ok(false);
    }
    let (frame, outcome, reason) = if matches!(row.state, State::Prepared | State::Authorized) {
        let reason = approval_cards::RESTART_REASON;
        (not_started(key, reason), "not_started", Some(reason))
    } else {
        // Keys become reusable after their ledger row is deleted. Only
        // the task linked to this admission is evidence of its execution;
        // a previous task carrying the same consumer key is not.
        if let Some(task) = &row.task_id {
            let found = conn.prepare_cached("SELECT 1 FROM bash_tasks WHERE task_id=?1 AND json_extract(metadata,'$.call_key.requester')=?2 AND json_extract(metadata,'$.call_key.key')=?3 LIMIT 1")?
                .exists(params![task,key.carrier,key.call_key])?;
            if found {
                conn.prepare_cached(
                    "UPDATE call_ledger SET recovered=1 WHERE carrier=?1 AND call_key=?2",
                )?
                .execute(params![key.carrier, key.call_key])?;
                return Ok(false);
            }
        }
        if has_held_reply(&row) {
            let unknown = row
                .task_id
                .as_deref()
                .map_or_else(unknown_held_result, |task| {
                    unknown_bash_result(task, None, "")
                });
            (unknown, "outcome_unknown", None)
        } else {
            (not_retained(key, "unknown"), "unknown", None)
        }
    };
    #[cfg(any(test, feature = "test-support"))]
    run_after_ledger_read(conn);
    settle_row_with_body(
        conn,
        &row,
        &frame,
        outcome,
        reason,
        now_ms(),
        None,
        None,
        Some(below_session_bound),
    )?;
    Ok(true)
}

/// Project actors share the tracked connection. Attaching a second registry
/// to that connection is not a provider restart. Weak references also avoid
/// keeping closed databases alive or confusing a reused allocation address.
///
/// Does nothing outside the provider process: a standalone session opening
/// the shared aft.db has no ledger rows of its own, and every unsettled row
/// there may belong to a module that is still running the call.
pub fn recover_pool_once(pool: &std::sync::Arc<super::DbMutex>) -> rusqlite::Result<()> {
    if !is_provider_process() {
        return Ok(());
    }
    type Pool = super::DbMutex;
    static RECOVERED: std::sync::LazyLock<std::sync::Mutex<Vec<std::sync::Weak<Pool>>>> =
        std::sync::LazyLock::new(Default::default);
    let mut recovered = RECOVERED
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    recovered.retain(|old| old.strong_count() != 0);
    if recovered.iter().any(|old| {
        old.upgrade()
            .is_some_and(|old| std::sync::Arc::ptr_eq(&old, pool))
    }) {
        return Ok(());
    }
    let conn = pool.lock().map_err(|_| rusqlite::Error::InvalidQuery)?;
    if super::grant_ids::writable(&conn)? {
        recover(&conn)?;
    }
    recovered.push(std::sync::Arc::downgrade(pool));
    Ok(())
}

/// Link the task born during this admitted v1 dispatch, never a legacy task
/// or a later snapshot of an older task sharing a reusable consumer key.
pub fn link_task(conn: &Connection, key: &Key, task_id: &str) -> rusqlite::Result<()> {
    conn.execute("UPDATE call_ledger SET task_id=?3 WHERE carrier=?1 AND call_key=?2 AND state='DispatchStarted' AND task_id IS NULL", params![key.carrier,key.call_key,task_id])?;
    Ok(())
}

/// Task observations settle only the exact restart-recovered execution;
/// live executions record their actual bounded terminal frame at the edge.
pub fn observe_task(
    conn: &Connection,
    carrier: &str,
    call_key: &str,
    task_id: &str,
    result: Option<&RecordedFrame>,
    outcome: &str,
) -> rusqlite::Result<bool> {
    observe_task_with_tool_result_source(
        conn, carrier, call_key, task_id, result, outcome, None, None,
    )
    .map(|observation| observation.recovered)
}

pub struct TaskObservation {
    pub recovered: bool,
    pub delivered_held_result: bool,
    pub settled_notice_fallback: bool,
}

/// Remember the notice lane before ending its abandoned hold with the existing
/// unknown-outcome response. The marker survives restart without freezing a
/// withdrawal answer or allowing a later recovery to publish the real result.
pub fn settle_task_notice_fallback(
    conn: &Connection,
    key: &Key,
    task_id: &str,
) -> rusqlite::Result<bool> {
    let tx = rusqlite::Transaction::new_unchecked(conn, rusqlite::TransactionBehavior::Immediate)?;
    let Some(row) = get(&tx, key)? else {
        return Ok(false);
    };
    if row.state != State::DispatchStarted
        || row.task_id.as_deref() != Some(task_id)
        || !has_held_reply(&row)
        || row.withdraw_answer.is_some()
    {
        return Ok(false);
    }
    let mut held: Value = serde_json::from_slice(&row.frame.as_ref().unwrap().body)
        .map_err(|error| rusqlite::Error::ToSqlConversionFailure(Box::new(error)))?;
    if held["_aft_withdrawn"] == true {
        return Ok(false);
    }
    held["_aft_recovery_notice"] = json!(true);
    // This write intentionally commits independently: a failed settlement must
    // leave startup recovery enough information to choose the same lane.
    tx.execute("UPDATE call_ledger SET frame_body=?3 WHERE carrier=?1 AND call_key=?2 AND state='DispatchStarted' AND task_id=?4",
        params![key.carrier,key.call_key,held.to_string().into_bytes(),task_id])?;
    tx.commit()?;
    settle(
        conn,
        key,
        &unknown_held_result(),
        "outcome_unknown",
        None,
        now_ms(),
    )
}

#[allow(clippy::too_many_arguments)]
pub fn observe_task_with_tool_result_source(
    conn: &Connection,
    carrier: &str,
    call_key: &str,
    task_id: &str,
    result: Option<&RecordedFrame>,
    outcome: &str,
    body: Option<&[u8]>,
    unknown_result: Option<&RecordedFrame>,
) -> rusqlite::Result<TaskObservation> {
    let key = Key {
        carrier: carrier.into(),
        call_key: call_key.into(),
    };
    // Almost every observation is of a live call, which its own reply settles.
    // Answer those from one read, without reserving the writer or waking
    // anyone. A row that becomes recovered later gets its own observation.
    let recovered = settles_through_task(conn, &key, task_id)?;
    let Some(frame) = result.filter(|_| recovered) else {
        return Ok(TaskObservation {
            recovered,
            delivered_held_result: false,
            settled_notice_fallback: false,
        });
    };
    #[cfg(any(test, feature = "test-support"))]
    run_after_ledger_read(conn);
    let tx = rusqlite::Transaction::new_unchecked(conn, rusqlite::TransactionBehavior::Immediate)?;
    // The read above is not part of this transaction: a withdrawal, or another
    // delivery of the same result, may have settled the row since.
    let recovered = settles_through_task(&tx, &key, task_id)?;
    if recovered {
        let row = get(&tx, &key)?;
        if row.as_ref().is_some_and(has_held_reply) {
            if row
                .as_ref()
                .and_then(|row| row.frame.as_ref())
                .is_some_and(|held| {
                    serde_json::from_slice::<Value>(&held.body)
                        .is_ok_and(|held| held["_aft_recovery_notice"] == true)
                })
            {
                settle_row(
                    &tx,
                    row.as_ref().unwrap(),
                    &unknown_held_result(),
                    "outcome_unknown",
                    None,
                    now_ms(),
                    None,
                )?;
                tx.commit()?;
                settled();
                return Ok(TaskObservation {
                    recovered,
                    delivered_held_result: false,
                    settled_notice_fallback: true,
                });
            }
            let frame = if outcome == "unknown" {
                unknown_result
                    .cloned()
                    .unwrap_or_else(|| unknown_bash_result(task_id, None, ""))
            } else {
                let structured = row
                    .as_ref()
                    .and_then(|row| row.frame.as_ref())
                    .and_then(|frame| serde_json::from_slice::<Value>(&frame.body).ok())
                    .is_some_and(|held| held["_aft_include_structured"] == true);
                project_held_result(frame, body, structured).map_err(|error| {
                    rusqlite::Error::ToSqlConversionFailure(Box::new(std::io::Error::other(error)))
                })?
            };
            let row = row.unwrap();
            validate_tool_result_source(&frame, body)?;
            let withdrawn = row.frame.as_ref().is_some_and(|frame| {
                serde_json::from_slice::<Value>(&frame.body)
                    .is_ok_and(|held| held["_aft_withdrawn"] == true)
            });
            let delivered_held_result = row.withdraw_answer.is_none() && !withdrawn;
            settle_row(
                &tx,
                &row,
                &frame,
                &self::outcome(&frame),
                None,
                now_ms(),
                body,
            )?;
            if delivered_held_result {
                // Commit the late call result and its completion acknowledgement
                // together, so restart cannot replay a second delivery lane.
                super::bash_tasks::record_task_write(
                    tx.execute(
                        "UPDATE bash_tasks SET completion_delivered=1 WHERE task_id=?1",
                        [task_id],
                    ),
                    task_id,
                )?;
            }
            tx.commit()?;
            settled();
            return Ok(TaskObservation {
                recovered,
                delivered_held_result,
                settled_notice_fallback: false,
            });
        }
        if let Some(row) = row {
            validate_tool_result_source(frame, body)?;
            settle_row(&tx, &row, frame, outcome, None, now_ms(), body)?;
        }
        tx.commit()?;
        settled();
    }
    Ok(TaskObservation {
        recovered,
        delivered_held_result: false,
        settled_notice_fallback: false,
    })
}

/// Whether the call is still open and only its task's result can settle it,
/// because a restart or a detach ended the reply that was waiting for it.
fn settles_through_task(conn: &Connection, key: &Key, task_id: &str) -> rusqlite::Result<bool> {
    Ok(conn
        .query_row(
            "SELECT recovered=1 AND state='DispatchStarted' AND task_id=?3 FROM call_ledger WHERE carrier=?1 AND call_key=?2",
            params![key.carrier, key.call_key, task_id],
            |r| r.get(0),
        )
        .optional()?
        .unwrap_or(false))
}

#[cfg(feature = "test-timing-hooks")]
fn crash_point(state: State) {
    if !matches!(state, State::Prepared | State::Authorized) {
        return;
    }
    let Some(path) = std::env::var_os("AFT_TEST_CALL_LEDGER_CONTROL") else {
        return;
    };
    let Ok(bytes) = std::fs::read(path) else {
        return;
    };
    let Ok(value) = serde_json::from_slice::<Value>(&bytes) else {
        return;
    };
    if value["point"].as_str() != Some(state.as_str()) {
        return;
    }
    let Some(signal) = value["signal_path"].as_str() else {
        return;
    };
    if std::fs::write(signal, state.as_str()).is_ok() {
        // The harness kills this process after observing the committed state.
        loop {
            std::thread::park();
        }
    }
}
#[cfg(not(feature = "test-timing-hooks"))]
fn crash_point(_: State) {}

fn new_event_id() -> String {
    let mut id = [0u8; 16];
    getrandom::fill(&mut id).expect("operating system random source for call event ids");
    id.iter().map(|byte| format!("{byte:02x}")).collect()
}

#[cfg(any(test, feature = "test-support"))]
type LedgerReadHook = Box<dyn FnOnce(&Connection)>;
#[cfg(any(test, feature = "test-support"))]
type RecoveryReadHook = Box<dyn FnOnce(&Connection, &Key)>;
#[cfg(any(test, feature = "test-support"))]
thread_local! {
    static AFTER_LEDGER_READ: std::cell::RefCell<Option<LedgerReadHook>> = const { std::cell::RefCell::new(None) };
    static BEFORE_RECOVERY_READ: std::cell::RefCell<Option<RecoveryReadHook>> = const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
thread_local! {
    /// Terminal bodies this thread parsed.
    static BODY_PARSES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    /// Settlement hints this thread sent.
    static SETTLED_HINTS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(any(test, feature = "test-support"))]
fn run_after_ledger_read(conn: &Connection) {
    let hook = AFTER_LEDGER_READ.with(|slot| slot.borrow_mut().take());
    if let Some(hook) = hook {
        hook(conn);
    }
}

#[cfg(any(test, feature = "test-support"))]
fn run_before_recovery_read(conn: &Connection, key: &Key) {
    let hook = BEFORE_RECOVERY_READ.with(|slot| slot.borrow_mut().take());
    if let Some(hook) = hook {
        hook(conn, key);
    }
}

#[cfg(any(test, feature = "test-support"))]
#[cfg_attr(not(test), allow(dead_code, unused_imports))]
pub mod tests {
    #[cfg(test)]
    #[test]
    fn unknown_bash_result_remote_with_output() {
        let frame = super::unknown_bash_result("bash-task", Some("remote-job"), "partial output\n");
        let body: serde_json::Value = serde_json::from_slice(&frame.body).unwrap();
        assert_eq!(body["content"][0]["text"], "Task bash-task: outcome unknown (AFT lost the result of build-server job remote-job).\nOutput received before that:\npartial output\nCheck this task with bash_status before running the command again.");
    }
    #[cfg(test)]
    #[test]
    fn unknown_bash_result_remote_without_output() {
        let frame = super::unknown_bash_result("bash-task", Some("remote-job"), "");
        let body: serde_json::Value = serde_json::from_slice(&frame.body).unwrap();
        assert_eq!(body["content"][0]["text"], "Task bash-task: outcome unknown (AFT lost the result of build-server job remote-job).\nCheck this task with bash_status before running the command again.");
    }
    #[cfg(test)]
    #[test]
    fn unknown_bash_result_changes_only_text() {
        let original = super::unknown_held_result();
        for frame in [
            super::unknown_bash_result("bash-task", Some("remote-job"), "partial output"),
            super::unknown_bash_result("bash-task", Some("remote-job"), ""),
            super::unknown_bash_result("bash-task", None, "local output"),
            super::unknown_bash_result_missing_root("bash-task"),
        ] {
            assert_eq!(frame.ty, original.ty);
            let mut body: serde_json::Value = serde_json::from_slice(&frame.body).unwrap();
            assert!(!body["content"][0]["text"].as_str().unwrap().is_empty());
            body["content"][0]["text"] = serde_json::json!("");
            assert_eq!(
                body,
                serde_json::json!({"content":[{"type":"text","text":""}],"isError":true,"errorCode":"outcome_unknown"})
            );
        }
    }
    #[cfg(test)]
    #[test]
    fn first_reply_held_column_is_additive_in_both_open_modes() {
        use super::*;
        use crate::db::{self, OpenMode};

        for mode in [OpenMode::Deferred, OpenMode::SingleAttempt] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("aft.db");
            let call = key("reserved:broca");
            let (version, entry) = {
                let mut conn = Connection::open(&path).unwrap();
                let version = db::run_migrations(&mut conn).unwrap();
                admit(
                    &conn,
                    &call,
                    "digest",
                    Some(&scope("reserved:prefrontal")),
                    State::DispatchStarted,
                )
                .unwrap();
                settle(&conn, &call, &success(), "ok", None, 100).unwrap();
                let row = get(&conn, &call).unwrap().unwrap();
                (version, row.late_entry.unwrap())
            };
            for _ in 0..2 {
                let conn = db::open_with_mode(&path, mode).unwrap();
                assert_eq!(db::current_schema_version(&conn).unwrap(), version);
                let (held, stored): (Option<i64>, String) = conn
                    .query_row(
                        "SELECT first_reply_held,late_entry FROM call_ledger",
                        [],
                        |row| Ok((row.get(0)?, row.get(1)?)),
                    )
                    .unwrap();
                assert_eq!(held, None);
                assert_eq!(stored, entry);
            }
        }
    }

    #[cfg(test)]
    #[test]
    fn recovery_refresh_preserves_first_reply_held_through_settlement() {
        use super::*;

        let conn = database();
        let initial_hold = br#"{"held":{"reason":"running"},"_aft_watch_incarnation":"old"}"#;
        let refreshed_hold = br#"{"held":{"reason":"running"},"_aft_watch_incarnation":"new"}"#;
        for (carrier, marker) in [("reserved:broca", Some(1_i64)), ("reserved:old", None)] {
            let call = key(carrier);
            admit(&conn, &call, "digest", None, State::DispatchStarted).unwrap();
            if marker.is_some() {
                hold_watch(&conn, &call, initial_hold).unwrap();
            } else {
                conn.execute(
                    "UPDATE call_ledger SET frame_type='Response',frame_body=?1 WHERE carrier=?2",
                    params![initial_hold, carrier],
                )
                .unwrap();
            }
            refresh_watch_hold(&conn, &call, refreshed_hold).unwrap();
            assert_eq!(
                get(&conn, &call).unwrap().unwrap().frame.unwrap().body,
                refreshed_hold,
            );
            settle(&conn, &call, &success(), "ok", None, 100).unwrap();
            let stored: Option<i64> = conn
                .query_row(
                    "SELECT first_reply_held FROM call_ledger WHERE carrier=?1",
                    [carrier],
                    |row| row.get(0),
                )
                .unwrap();
            assert_eq!(stored, marker);
        }
    }

    #[cfg(test)]
    #[test]
    fn schema_29_preserves_schema_28_rows_and_indexes_but_allows_carrier_custody() {
        use super::*;
        let mut conn = Connection::open_in_memory().unwrap();
        conn.execute_batch("PRAGMA foreign_keys=ON;").unwrap();
        crate::db::run_migrations_supported(&mut conn, 28).unwrap();
        conn.execute_batch("INSERT INTO call_ledger(carrier,call_key,digest,state,owner,scope_ref,scope_epoch,custodian,task_id,withdraw_answer,frame_type,frame_body,outcome,event_id,settled_at,seq,acked,late_entry,recovered,tool_result_source)
            VALUES ('broca','old','digest','DispatchStarted','core','worker',7,'core','task',x'0102','Response',x'0304','ok','event',123,4,1,'entry',1,x'7b7d');
            INSERT INTO call_ledger(carrier,call_key,digest,state,event_id) VALUES ('broca','unscoped','other','Authorized','other-event');
            INSERT INTO call_ledger_ack(custodian,through_seq,last_seq) VALUES ('core',3,5);
            INSERT INTO call_ledger_updates(carrier,call_key,approval_key,ordinal,custodian,seq,event_id,settled_at,entry) VALUES ('broca','old','approval',1,'core',5,'update',122,'saved-update');").unwrap();
        let snapshot = |conn: &Connection, table: &str| {
            let mut stmt = conn
                .prepare(&format!("SELECT * FROM {table} ORDER BY 1,2"))
                .unwrap();
            stmt.query_map([], |row| {
                (0..row.as_ref().column_count())
                    .map(|i| row.get::<_, rusqlite::types::Value>(i))
                    .collect::<rusqlite::Result<Vec<_>>>()
            })
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap()
        };
        let tables = ["call_ledger", "call_ledger_updates", "call_ledger_ack"];
        let before: Vec<_> = tables.iter().map(|table| snapshot(&conn, table)).collect();
        crate::db::run_migrations(&mut conn).unwrap();
        assert_eq!(
            crate::db::current_schema_version(&conn).unwrap(),
            crate::db::CURRENT_SCHEMA_VERSION
        );
        for (table, before) in tables.iter().zip(before) {
            assert_eq!(
                snapshot(&conn, table),
                before,
                "{table} changed during migration"
            );
        }
        let indexes: i64 = conn.query_row("SELECT count(*) FROM sqlite_master WHERE type='index' AND name IN ('idx_call_ledger_retention','idx_call_ledger_custodian','idx_call_ledger_task','idx_call_ledger_updates_cursor')", [], |row| row.get(0)).unwrap();
        assert_eq!(indexes, 4);
        let key = Key {
            carrier: "broca".into(),
            call_key: "new".into(),
        };
        let scope = ScopeIdentity {
            owner: "core".into(),
            scope_ref: "worker".into(),
            scope_epoch: 7,
        };
        admit(&conn, &key, "new", Some(&scope), State::DispatchStarted).unwrap();
        assert_eq!(
            get(&conn, &key).unwrap().unwrap().custodian.as_deref(),
            Some("broca")
        );
        assert_eq!(
            get(
                &conn,
                &Key {
                    carrier: "broca".into(),
                    call_key: "old".into()
                }
            )
            .unwrap()
            .unwrap()
            .custodian
            .as_deref(),
            Some("core")
        );
    }
    #[cfg(test)]
    #[test]
    fn scope_end_fences_only_matching_pre_dispatch_rows() {
        let conn = database();
        let own = scope("owner-a");
        for (carrier, state, stamp) in [
            ("prepared", State::Prepared, own.clone()),
            ("authorized", State::Authorized, own.clone()),
            ("started", State::DispatchStarted, own.clone()),
            ("other-owner", State::Prepared, scope("owner-b")),
            (
                "other-epoch",
                State::Prepared,
                ScopeIdentity {
                    scope_epoch: own.scope_epoch + 1,
                    ..own.clone()
                },
            ),
        ] {
            admit(&conn, &key(carrier), "content", Some(&stamp), state).unwrap();
        }
        let ended = end_scope(&conn, &own, now_ms()).unwrap();
        assert_eq!(ended.len(), 2);
        for carrier in ["prepared", "authorized"] {
            let row = get(&conn, &key(carrier)).unwrap().unwrap();
            assert_eq!(row.state, State::Settled);
            assert_eq!(
                serde_json::from_slice::<Value>(&row.withdraw_answer.unwrap()).unwrap(),
                json!({"answer":"refused","reason":"scope_ended"})
            );
            assert_eq!(
                serde_json::from_str::<Value>(row.late_entry.as_ref().unwrap()).unwrap()["reason"],
                "scope_ended"
            );
            assert!(!transition(
                &conn,
                &key(carrier),
                State::Authorized,
                State::DispatchStarted
            )
            .unwrap());
        }
        assert_eq!(
            get(&conn, &key("started")).unwrap().unwrap().state,
            State::DispatchStarted
        );
        for carrier in ["other-owner", "other-epoch"] {
            assert_eq!(
                get(&conn, &key(carrier)).unwrap().unwrap().state,
                State::Prepared
            );
        }
        assert!(end_scope(&conn, &own, now_ms()).unwrap().is_empty());
    }
    use super::*;
    #[cfg(test)]
    #[test]
    fn approved_dispatch_checks_ended_scope_even_when_settlement_left_it_prepared() {
        let dir = tempfile::tempdir().unwrap();
        let conn = crate::db::open(&dir.path().join("aft.db")).unwrap();
        let scope = ScopeIdentity {
            owner: "reserved:prefrontal-core".into(),
            scope_ref: "run:ended".into(),
            scope_epoch: 7,
        };
        let key = Key {
            carrier: "reserved:basal".into(),
            call_key: "approved".into(),
        };
        admit(&conn, &key, "digest", Some(&scope), State::Prepared).unwrap();
        let origin = crate::db::access_grants::ScopeKey {
            owner: serde_json::to_string(&subc_protocol::Principal::Reserved {
                module_id: "prefrontal-core".into(),
            })
            .unwrap(),
            scope_ref: scope.scope_ref.clone(),
            epoch: scope.scope_epoch,
        };
        crate::db::access_grants::end_scope_grants(&conn, &origin).unwrap();
        assert!(!begin_approved(&conn, &key).unwrap());
        assert_eq!(get(&conn, &key).unwrap().unwrap().state, State::Prepared);
        // The answer is still refused after retention deleted the scope's row.
        use crate::db::access_scope_ends::{sweep_on, RETENTION_MS};
        assert_eq!(sweep_on(&conn, now_ms() + 2 * RETENTION_MS).unwrap(), 1);
        assert!(!begin_approved(&conn, &key).unwrap());
        assert_eq!(get(&conn, &key).unwrap().unwrap().state, State::Prepared);
        let live_scope = ScopeIdentity {
            scope_ref: "run:live".into(),
            ..scope
        };
        let live = Key {
            call_key: "live".into(),
            ..key
        };
        admit(&conn, &live, "digest", Some(&live_scope), State::Prepared).unwrap();
        assert!(begin_approved(&conn, &live).unwrap());
        assert_eq!(
            get(&conn, &live).unwrap().unwrap().state,
            State::DispatchStarted
        );
    }
    #[cfg(test)]
    #[test]
    fn concurrent_ledger_writers_do_not_upgrade_stale_snapshots() {
        const CHILD_DB: &str = "AFT_LEDGER_RACE_DB";
        const CHILD_OP: &str = "AFT_LEDGER_RACE_OPERATION";
        const CHILD_RETRY: &str = "AFT_LEDGER_RACE_RETRY";
        let competitor = |path: &std::path::Path, operation: &str, retry: bool| {
            let mut command = std::process::Command::new(std::env::current_exe().unwrap());
            command.args(["db::call_ledger::tests::concurrent_ledger_writers_do_not_upgrade_stale_snapshots", "--exact", "--nocapture"])
                .env(CHILD_DB, path).env(CHILD_OP, operation);
            if retry {
                command.env(CHILD_RETRY, "1");
            } else {
                command.env_remove(CHILD_RETRY);
            }
            let output = command.output().unwrap();
            assert!(
                output.status.success(),
                "competitor: {} {}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
        };
        if let Some(path) = std::env::var_os(CHILD_DB) {
            let conn = Connection::open(path).unwrap();
            conn.busy_timeout(std::time::Duration::ZERO).unwrap();
            let retry = std::env::var_os(CHILD_RETRY).is_some();
            let result = if std::env::var(CHILD_OP).unwrap() == "admit" {
                admit(&conn, &key("race"), "digest", None, State::DispatchStarted).map(
                    |admission| {
                        if retry {
                            matches!(admission, Admission::Repeat(_))
                        } else {
                            !matches!(admission, Admission::Conflict)
                        }
                    },
                )
            } else {
                settle(&conn, &key("race"), &success(), "ok", None, 100)
                    .map(|changed| !retry || !changed)
            };
            match result {
                Ok(expected) => {
                    assert!(expected, "competitor did not repeat or settle idempotently")
                }
                Err(error) => assert!(
                    !retry
                        && matches!(error, rusqlite::Error::SqliteFailure(ref code, _) if code.code == rusqlite::ErrorCode::DatabaseBusy),
                    "unexpected competitor error: {error}"
                ),
            }
            return;
        }
        let mut failures = Vec::new();
        for operation in ["admit", "settle"] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("ledger.sqlite");
            let mut conn = Connection::open(&path).unwrap();
            crate::db::run_migrations(&mut conn).unwrap();
            conn.execute_batch("PRAGMA journal_mode=WAL").unwrap();
            if operation == "settle" {
                admit(&conn, &key("race"), "digest", None, State::DispatchStarted).unwrap();
            }
            let competed = std::rc::Rc::new(std::cell::Cell::new(false));
            let hook_competed = competed.clone();
            let hook_path = path.clone();
            AFTER_LEDGER_READ.with(|slot| {
                *slot.borrow_mut() = Some(Box::new(move |_| {
                    hook_competed.set(true);
                    competitor(&hook_path, operation, false);
                }))
            });
            if operation == "admit" {
                let result = admit(&conn, &key("race"), "digest", None, State::DispatchStarted);
                assert!(competed.get(), "admission competitor did not run");
                if let Err(error) = &result {
                    failures.push(format!("admit: {error}"));
                    continue;
                }
                assert!(matches!(result.unwrap(), Admission::New));
                assert!(matches!(
                    admit(&conn, &key("race"), "digest", None, State::DispatchStarted).unwrap(),
                    Admission::Repeat(_)
                ));
            } else {
                let result = settle(&conn, &key("race"), &success(), "ok", None, 100);
                assert!(competed.get(), "settlement competitor did not run");
                if let Err(error) = &result {
                    failures.push(format!("settle: {error}"));
                    continue;
                }
                assert!(result.unwrap());
                assert!(!settle(&conn, &key("race"), &success(), "ok", None, 100).unwrap());
            }
            competitor(&path, operation, true);
        }
        assert!(
            failures.is_empty(),
            "stale transaction upgrades: {failures:?}"
        );
    }
    #[cfg(test)]
    #[test]
    fn corrupt_expired_ledger_entry_returns_error_without_mutation() {
        for damaged in ["{", "[]", "null"] {
            let conn = database();
            let key = key("corrupt");
            admit(
                &conn,
                &key,
                "digest",
                Some(&scope("owner")),
                State::DispatchStarted,
            )
            .unwrap();
            settle(&conn, &key, &success(), "ok", None, 100).unwrap();
            conn.execute("UPDATE call_ledger SET late_entry=?1", [damaged])
                .unwrap();
            assert!(reduce_expired(&conn, &key, 100 + RETENTION_MS).is_err());
            let row = get(&conn, &key).unwrap().unwrap();
            assert_eq!(row.late_entry.as_deref(), Some(damaged));
            assert_eq!(row.frame.unwrap().body, success().body);
        }
    }
    #[cfg(test)]
    #[test]
    fn ledger_recovery_tolerates_concurrent_row_removal() {
        let conn = database();
        let key = key("disappearing");
        admit(&conn, &key, "digest", None, State::Prepared).unwrap();
        BEFORE_RECOVERY_READ.with(|slot| {
            *slot.borrow_mut() = Some(Box::new(|conn, key| {
                conn.execute(
                    "DELETE FROM call_ledger WHERE carrier=?1 AND call_key=?2",
                    params![key.carrier, key.call_key],
                )
                .unwrap();
            }))
        });
        recover(&conn).unwrap();
        assert!(get(&conn, &key).unwrap().is_none());
    }

    #[test]
    fn ledger_recovery_resumes_after_an_interrupted_batch() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("aft.db");
        let baseline = dir.path().join("uninterrupted.db");
        let conn = crate::db::open(&path).unwrap();
        let small = scope("owner");
        for i in 0..5 {
            admit_recovery_call(&conn, i, &small);
        }
        conn.execute("VACUUM INTO ?1", [baseline.to_str().unwrap()])
            .unwrap();
        // Fail after one batch has committed and the next has settled one row.
        conn.execute_batch(
            "CREATE TRIGGER fail_in_second_batch BEFORE UPDATE OF state ON call_ledger
            WHEN NEW.state='Settled' AND (SELECT count(*) FROM call_ledger WHERE state='Settled')=3
            BEGIN SELECT RAISE(ABORT, 'injected recovery interruption'); END",
        )
        .unwrap();
        let error = recover_in_batches(&conn, 2).unwrap_err();
        assert!(error.to_string().contains("injected recovery interruption"));
        let committed: i64 = conn
            .query_row(
                "SELECT count(*) FROM call_ledger WHERE state='Settled'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(committed, 2);
        drop(conn);

        let conn = crate::db::open(&path).unwrap();
        conn.execute_batch("DROP TRIGGER fail_in_second_batch")
            .unwrap();
        recover_in_batches(&conn, 2).unwrap();
        let baseline = crate::db::open(&baseline).unwrap();
        recover_in_batches(&baseline, 2).unwrap();
        let expected = recovered_rows(&baseline);
        assert_eq!(expected.len(), 5);
        assert_eq!(recovered_rows(&conn), expected);
    }

    #[test]
    fn ledger_recovery_batches_enforce_the_same_session_limit_as_single_rows() {
        fn fixture() -> Connection {
            let conn = database();
            let small = scope("owner");
            let full = ScopeIdentity {
                scope_ref: "full-session".into(),
                ..small.clone()
            };
            for i in 0..UNACKED_RESULTS_MAX + 4 {
                admit_recovery_call(&conn, i, if i < 2 { &small } else { &full });
            }
            conn
        }
        let single = fixture();
        let batched = fixture();
        recover_in_batches(&single, 1).unwrap();
        recover(&batched).unwrap();
        let expected = recovered_rows(&single);
        assert_eq!(
            expected
                .iter()
                .filter(|row| row.1 == "full-session")
                .count(),
            UNACKED_RESULTS_MAX
        );
        assert_eq!(expected.len(), UNACKED_RESULTS_MAX + 2);
        assert_eq!(recovered_rows(&batched), expected);
    }

    fn admit_recovery_call(conn: &Connection, i: usize, scope: &ScopeIdentity) {
        let key = Key {
            carrier: "direct".into(),
            call_key: format!("call-{i:04}"),
        };
        let state = if i % 2 == 0 {
            State::Prepared
        } else {
            State::DispatchStarted
        };
        assert!(matches!(
            admit(conn, &key, "digest", Some(scope), state).unwrap(),
            Admission::New
        ));
    }

    fn recovered_rows(conn: &Connection) -> Vec<(String, String, i64, String, Vec<u8>)> {
        conn.prepare(
            "SELECT call_key,scope_ref,seq,outcome,frame_body FROM call_ledger ORDER BY call_key",
        )
        .unwrap()
        .query_map([], |row| {
            Ok((
                row.get(0)?,
                row.get(1)?,
                row.get(2)?,
                row.get(3)?,
                row.get(4)?,
            ))
        })
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap()
    }
    #[cfg(test)]
    #[test]
    fn ledger_sweep_rolls_back_earlier_deletes_on_failure() {
        let conn = database();
        for carrier in ["a", "b"] {
            admit(&conn, &key(carrier), "digest", None, State::DispatchStarted).unwrap();
            settle(&conn, &key(carrier), &success(), "ok", None, 100).unwrap();
        }
        conn.execute_batch("CREATE TRIGGER fail_second_delete BEFORE DELETE ON call_ledger WHEN OLD.carrier='b' BEGIN SELECT RAISE(ABORT, 'injected delete failure'); END").unwrap();
        assert!(sweep(&conn, 100 + RETENTION_MS).is_err());
        assert!(
            get(&conn, &key("a")).unwrap().is_some(),
            "earlier batch deletion was not rolled back"
        );
        assert!(get(&conn, &key("b")).unwrap().is_some());
    }

    #[cfg(test)]
    fn expiry_at_capacity_fixture() -> (Connection, i64) {
        let conn = database();
        let scope = scope("scope-owner");
        let frame = success();
        for index in 0..EXPIRED_ENTRIES_MAX + UNACKED_RESULTS_MAX {
            let key = expiry_fixture_key(index);
            let old = index < EXPIRED_ENTRIES_MAX;
            admit(&conn, &key, "digest", Some(&scope), State::DispatchStarted).unwrap();
            settle(&conn, &key, &frame, "ok", None, if old { 1 } else { 101 }).unwrap();
            if old {
                reduce_expired(&conn, &key, RETENTION_MS + 1).unwrap();
            }
        }
        assert_eq!(expired_fixture_count(&conn), EXPIRED_ENTRIES_MAX);
        (conn, RETENTION_MS + 101)
    }

    #[cfg(test)]
    fn expiry_fixture_key(index: usize) -> Key {
        Key {
            carrier: "expiry-carrier".into(),
            call_key: format!("key-{index:04}"),
        }
    }

    #[cfg(test)]
    fn expired_fixture_count(conn: &Connection) -> usize {
        conn.query_row(
            "SELECT count(*) FROM call_ledger WHERE custodian='expiry-carrier' AND json_extract(late_entry, '$.kind')='expired'",
            [],
            |row| read_usize(row, 0),
        ).unwrap()
    }

    #[cfg(test)]
    #[test]
    fn ledger_expiry_keeps_tombstone_cap_after_sweep() {
        let (conn, now) = expiry_at_capacity_fixture();
        assert_eq!(sweep(&conn, now).unwrap(), SWEEP_BATCH);
        assert_eq!(expired_fixture_count(&conn), EXPIRED_ENTRIES_MAX);
        assert!(get(&conn, &expiry_fixture_key(SWEEP_BATCH - 1))
            .unwrap()
            .is_none());
        assert!(get(&conn, &expiry_fixture_key(SWEEP_BATCH))
            .unwrap()
            .is_some());
    }

    #[cfg(test)]
    #[test]
    fn ledger_expiry_keeps_tombstone_cap_during_late_results() {
        let (conn, now) = expiry_at_capacity_fixture();
        let cursor = Cursor {
            provider_incarnation: "incarnation".into(),
            seq: EXPIRED_ENTRIES_MAX as u64,
        };
        let page = late_results(
            &conn,
            "expiry-carrier",
            "incarnation",
            Some(&cursor),
            Some(1),
            now,
            4096,
        )
        .unwrap()
        .unwrap();
        let reply: Value = serde_json::from_slice(&page).unwrap();
        assert_eq!(reply["entries"][0]["kind"], "expired");
        assert_eq!(reply["cursor"]["seq"], cursor.seq + 1);
        assert_eq!(reply["more"], true);
        assert_eq!(expired_fixture_count(&conn), EXPIRED_ENTRIES_MAX);
        assert!(get(&conn, &expiry_fixture_key(0)).unwrap().is_none());
        assert!(get(&conn, &expiry_fixture_key(1)).unwrap().is_some());
    }

    pub fn database() -> Connection {
        let mut conn = Connection::open_in_memory().unwrap();
        crate::db::run_migrations(&mut conn).unwrap();
        ensure_first_reply_held(&conn).unwrap();
        conn
    }
    pub fn key(carrier: &str) -> Key {
        Key {
            carrier: carrier.into(),
            call_key: "key".into(),
        }
    }
    pub fn scope(owner: &str) -> ScopeIdentity {
        ScopeIdentity {
            owner: owner.into(),
            scope_ref: "same-ref".into(),
            scope_epoch: 7,
        }
    }
    fn success() -> RecordedFrame {
        RecordedFrame {
            ty: FrameType::Response,
            body: br#"{ "isError":false,"content":[{"type":"text","text":"kept"}] }"#.to_vec(),
        }
    }
    #[cfg(test)]
    #[test]
    fn tool_result_source_is_bounded_atomic_and_cleared_with_payload() {
        let conn = database();
        let key = key("retained-body");
        let scope = scope("owner");
        assert!(matches!(
            admit(&conn, &key, "digest", Some(&scope), State::DispatchStarted).unwrap(),
            Admission::New
        ));
        let legacy = success();
        let oversized = vec![b'x'; MAX_TOOL_RESULT_SOURCE_BYTES];
        assert!(settle_with_tool_result_source(
            &conn,
            &key,
            &legacy,
            "ok",
            None,
            1,
            Some(&oversized)
        )
        .is_err());
        assert!(conn
            .execute("UPDATE call_ledger SET tool_result_source=?1", [&oversized])
            .is_err());
        assert_eq!(
            get(&conn, &key).unwrap().unwrap().state,
            State::DispatchStarted
        );
        let body = br#"{"content":[{"type":"text","text":"private-projection"}],"isError":false}"#;
        conn.execute_batch("CREATE TRIGGER fail_result_body BEFORE UPDATE OF tool_result_source ON call_ledger WHEN NEW.tool_result_source IS NOT NULL BEGIN SELECT RAISE(ABORT,'injected result body failure'); END;").unwrap();
        assert!(
            settle_with_tool_result_source(&conn, &key, &legacy, "ok", None, 1, Some(body))
                .is_err()
        );
        let row = get_for_replay(&conn, &key).unwrap().unwrap();
        assert_eq!(row.state, State::DispatchStarted);
        assert!(
            row.frame.is_none() && row.tool_result_source.is_none() && row.late_entry.is_none()
        );
        conn.execute_batch("DROP TRIGGER fail_result_body").unwrap();
        assert!(
            settle_with_tool_result_source(&conn, &key, &legacy, "ok", None, 1, Some(body))
                .unwrap()
        );
        let row = get_for_replay(&conn, &key).unwrap().unwrap();
        assert_eq!(row.frame.as_ref().unwrap().body, legacy.body);
        assert_eq!(row.tool_result_source.as_deref(), Some(body.as_slice()));
        assert!(
            get(&conn, &key)
                .unwrap()
                .unwrap()
                .tool_result_source
                .is_none(),
            "ordinary scans do not load cached images"
        );
        assert_eq!(
            serde_json::from_str::<Value>(row.late_entry.as_ref().unwrap()).unwrap()["result"],
            serde_json::from_slice::<Value>(&legacy.body).unwrap()
        );
        assert!(!settled_answer(&row)
            .encode()
            .to_string()
            .contains("private-projection"));
        reduce_expired(&conn, &key, RETENTION_MS + 2).unwrap();
        assert!(get_for_replay(&conn, &key)
            .unwrap()
            .unwrap()
            .tool_result_source
            .is_none());

        let reduced = Key {
            carrier: "retained-body".into(),
            call_key: "reduced".into(),
        };
        admit(
            &conn,
            &reduced,
            "digest",
            Some(&scope),
            State::DispatchStarted,
        )
        .unwrap();
        settle_with_tool_result_source(&conn, &reduced, &legacy, "ok", None, 1, Some(body))
            .unwrap();
        reduce_payload(&conn, &get(&conn, &reduced).unwrap().unwrap()).unwrap();
        assert!(get_for_replay(&conn, &reduced)
            .unwrap()
            .unwrap()
            .tool_result_source
            .is_none());
        let near_limit = Key {
            carrier: "retained-body".into(),
            call_key: "near-limit".into(),
        };
        admit(&conn, &near_limit, "digest", None, State::DispatchStarted).unwrap();
        let mut large_body = body.to_vec();
        large_body.resize(MAX_TOOL_RESULT_SOURCE_BYTES - 1, b' ');
        assert!(settle_with_tool_result_source(
            &conn,
            &near_limit,
            &legacy,
            "ok",
            None,
            1,
            Some(&large_body)
        )
        .unwrap());
        assert_eq!(
            get_for_replay(&conn, &near_limit)
                .unwrap()
                .unwrap()
                .tool_result_source
                .unwrap()
                .len(),
            MAX_TOOL_RESULT_SOURCE_BYTES - 1
        );
    }
    #[cfg(test)]
    #[test]
    fn call_ledger_admission_repeats_each_state_and_rejects_content_and_scope_conflicts() {
        let conn = database();
        let key = key("reserved:carrier");
        let scope = scope("reserved:owner");
        assert!(matches!(
            admit(&conn, &key, "digest", Some(&scope), State::Prepared).unwrap(),
            Admission::New
        ));
        for state in [State::Prepared, State::Authorized, State::DispatchStarted] {
            assert!(
                matches!(admit(&conn,&key,"digest",Some(&scope),state).unwrap(),Admission::Repeat(row) if row.state == state)
            );
            assert!(matches!(
                admit(&conn, &key, "different", Some(&scope), state).unwrap(),
                Admission::Conflict
            ));
            for other in [
                None,
                Some(self::scope("other-owner")),
                Some(ScopeIdentity {
                    scope_ref: "other-ref".into(),
                    ..scope.clone()
                }),
                Some(ScopeIdentity {
                    scope_epoch: 8,
                    ..scope.clone()
                }),
            ] {
                assert!(matches!(
                    admit(&conn, &key, "digest", other.as_ref(), state).unwrap(),
                    Admission::Conflict
                ));
            }
            if state == State::Prepared {
                assert!(transition(&conn, &key, state, State::Authorized).unwrap());
            }
            if state == State::Authorized {
                assert!(transition(&conn, &key, state, State::DispatchStarted).unwrap());
            }
        }
        let frame = success();
        assert!(settle(&conn, &key, &frame, "ok", None, 100).unwrap());
        assert!(!settle(
            &conn,
            &key,
            &not_retained(&key, "unknown"),
            "unknown",
            None,
            200
        )
        .unwrap());
        assert!(!transition(&conn, &key, State::DispatchStarted, State::Authorized).unwrap());
        match admit(&conn, &key, "digest", Some(&scope), State::Prepared).unwrap() {
            Admission::Repeat(row) => {
                assert_eq!(row.state, State::Settled);
                assert_eq!(row.frame.unwrap().body, frame.body);
                assert_eq!(row.seq, Some(1));
            }
            _ => panic!("expected settled replay"),
        }
    }
    #[cfg(test)]
    #[test]
    fn call_ledger_restart_never_dispatches_prepared_or_authorized_and_unknown_is_not_completed() {
        let conn = database();
        let scope = scope("owner");
        for (carrier, state) in [
            ("prepared", State::Prepared),
            ("authorized", State::Authorized),
            ("read", State::DispatchStarted),
        ] {
            admit(&conn, &key(carrier), "digest", Some(&scope), state).unwrap();
        }
        recover(&conn).unwrap();
        recover(&conn).unwrap();
        for carrier in ["prepared", "authorized"] {
            let row = get(&conn, &key(carrier)).unwrap().unwrap();
            assert_eq!(row.state, State::Settled);
            assert_eq!(
                row.frame.unwrap().body,
                not_started(&key(carrier), "restart_before_dispatch").body
            );
            let entry: Value = serde_json::from_str(row.late_entry.as_deref().unwrap()).unwrap();
            assert_eq!(entry["kind"], "not_started");
            assert_eq!(entry["reason"], "restart_before_dispatch");
        }
        let row = get(&conn, &key("read")).unwrap().unwrap();
        assert_eq!(row.outcome.as_deref(), Some("unknown"));
        let entry: Value = serde_json::from_str(row.late_entry.as_deref().unwrap()).unwrap();
        assert_eq!(entry["kind"], "result");
        assert_eq!(entry["outcome"], "unknown");
        assert_eq!(entry["reduced"], true);
        assert_eq!(
            conn.query_row(
                "SELECT COUNT(*) FROM call_ledger WHERE seq IS NOT NULL",
                [],
                |r| r.get::<_, i64>(0)
            )
            .unwrap(),
            3
        );
    }
    #[cfg(test)]
    #[test]
    fn call_ledger_restart_does_not_attach_a_reused_key_to_an_old_task() {
        let conn = database();
        let key = key("reserved:carrier");
        conn.execute("INSERT INTO bash_tasks(harness,session_id,task_id,project_key,command,cwd,status,started_at,metadata) VALUES('h','s','old-task','p','command','cwd','completed',1,?1)", [json!({"call_key":{"requester":key.carrier,"key":key.call_key}}).to_string()]).unwrap();
        admit(
            &conn,
            &key,
            "new-read",
            Some(&scope("owner")),
            State::DispatchStarted,
        )
        .unwrap();
        recover(&conn).unwrap();
        let row = get(&conn, &key).unwrap().unwrap();
        assert_eq!(row.state, State::Settled);
        assert!(row.task_id.is_none());
        assert_eq!(row.outcome.as_deref(), Some("unknown"));
    }
    #[cfg(test)]
    #[test]
    fn call_ledger_recovered_shell_settles_one_result_and_never_restarts() {
        let conn = database();
        let key = key("reserved:carrier");
        let scope = scope("owner");
        admit(&conn, &key, "digest", Some(&scope), State::DispatchStarted).unwrap();
        conn.execute("INSERT INTO bash_tasks(harness,session_id,task_id,project_key,command,cwd,status,started_at,metadata) VALUES('h','s','task','p','command','cwd','running',1,?1)",[json!({"call_key":{"requester":key.carrier,"key":key.call_key}}).to_string()]).unwrap();
        link_task(&conn, &key, "task").unwrap();
        recover(&conn).unwrap();
        assert_eq!(
            get(&conn, &key).unwrap().unwrap().state,
            State::DispatchStarted
        );
        let result = json!({"isError":false,"content":[]});
        let frame = RecordedFrame {
            ty: FrameType::Response,
            body: serde_json::to_vec(&result).unwrap(),
        };
        observe_task(
            &conn,
            &key.carrier,
            &key.call_key,
            "task",
            Some(&frame),
            "ok",
        )
        .unwrap();
        observe_task(
            &conn,
            &key.carrier,
            &key.call_key,
            "task",
            Some(&frame),
            "ok",
        )
        .unwrap();
        let row = get(&conn, &key).unwrap().unwrap();
        assert_eq!(row.seq, Some(1));
        assert_eq!(
            row.frame.unwrap().body,
            serde_json::to_vec(&result).unwrap()
        );
        assert_eq!(
            serde_json::from_str::<Value>(row.late_entry.as_deref().unwrap()).unwrap()["kind"],
            "result"
        );
    }
    #[cfg(test)]
    #[test]
    fn call_ledger_expiry_preserves_outcome_identity_and_frozen_answer() {
        let conn = database();
        let key = key("carrier");
        let scope = scope("owner");
        admit(&conn, &key, "digest", Some(&scope), State::DispatchStarted).unwrap();
        settle(&conn, &key, &success(), "ok", None, 100).unwrap();
        conn.execute(
            "UPDATE call_ledger SET withdraw_answer=?1",
            [b"frozen".as_slice()],
        )
        .unwrap();
        let before = get(&conn, &key).unwrap().unwrap();
        reduce_expired(&conn, &key, 100 + RETENTION_MS - 1).unwrap();
        assert_eq!(
            get(&conn, &key).unwrap().unwrap().frame.unwrap().body,
            success().body
        );
        reduce_expired(&conn, &key, 100 + RETENTION_MS).unwrap();
        let row = get(&conn, &key).unwrap().unwrap();
        assert_eq!(row.frame.unwrap().body, not_retained(&key, "ok").body);
        assert_eq!(row.event_id, before.event_id);
        assert_eq!(row.withdraw_answer, Some(b"frozen".to_vec()));
        assert_eq!(
            serde_json::from_str::<Value>(row.late_entry.as_deref().unwrap()).unwrap()["kind"],
            "expired"
        );
    }
    #[cfg(test)]
    #[test]
    fn storage_maintenance_removes_the_whole_expired_backlog_in_short_holds() {
        use crate::db::compression_events::{run_write_chores, LedgerBacklog};
        use crate::db::connection_mutex::test_support::record_holds;
        let dir = tempfile::tempdir().unwrap();
        let db = crate::db::DbMutex::new(crate::db::open(&dir.path().join("aft.db")).unwrap());
        let now = 10 * RETENTION_MS;
        // Calls admitted while no maintenance ran for a long time.
        let expired = 5 * SWEEP_BATCH + 1;
        {
            let conn = db.lock().unwrap();
            let tx = conn.unchecked_transaction().unwrap();
            for index in 0..=expired {
                let key = key(&format!("call-{index}"));
                insert_call(&tx, &key, "digest", None, State::DispatchStarted).unwrap();
                let settled_at = if index < expired { 1 } else { now };
                tx.execute(
                    "UPDATE call_ledger SET state='Settled',settled_at=?3 WHERE carrier=?1 AND call_key=?2",
                    params![key.carrier, key.call_key, settled_at],
                )
                .unwrap();
            }
            tx.commit().unwrap();
        }
        let count = || -> i64 {
            db.lock()
                .unwrap()
                .query_row("SELECT count(*) FROM call_ledger", [], |row| row.get(0))
                .unwrap()
        };
        assert_eq!(count(), expired as i64 + 1);

        // A request using the connection when maintenance starts delays it; it
        // must not make this run give up.
        let (backlog, holds) = std::thread::scope(|threads| {
            let (held, is_held) = std::sync::mpsc::channel();
            threads.spawn(|| {
                let _conn = db.lock().unwrap();
                held.send(()).unwrap();
                std::thread::sleep(std::time::Duration::from_millis(100));
                drop(held);
            });
            is_held.recv().unwrap();
            record_holds(|| run_write_chores(&db, now))
        });
        assert_eq!(backlog, LedgerBacklog::None);
        assert_eq!(count(), 1, "only the call inside its retention stays");
        let batches = holds
            .iter()
            .filter(|hold| hold.sql.statements > SWEEP_BATCH as u64)
            .count();
        assert_eq!(batches, 5, "each full batch is a hold of its own");
    }

    #[cfg(test)]
    #[test]
    fn a_ledger_sweep_that_runs_out_of_time_reports_the_rest() {
        let dir = tempfile::tempdir().unwrap();
        let db = crate::db::DbMutex::new(crate::db::open(&dir.path().join("aft.db")).unwrap());
        for index in 0..=SWEEP_BATCH {
            let conn = db.lock().unwrap();
            let key = key(&format!("call-{index}"));
            admit(&conn, &key, "digest", None, State::DispatchStarted).unwrap();
            settle(&conn, &key, &success(), "ok", None, 1).unwrap();
        }
        let sweep = |budget| {
            sweep_backlog(
                &db,
                RETENTION_MS + 1,
                budget,
                std::time::Duration::from_secs(10),
            )
            .unwrap()
        };
        assert!(!sweep(std::time::Duration::ZERO));
        assert!(sweep(std::time::Duration::ZERO));
    }

    #[cfg(test)]
    #[test]
    fn call_ledger_owner_identity_unscoped_ack_drop_and_bounded_sweep() {
        let conn = database();
        for owner in ["owner-a", "owner-b"] {
            let key = key(owner);
            admit(
                &conn,
                &key,
                "digest",
                Some(&scope(owner)),
                State::DispatchStarted,
            )
            .unwrap();
            settle(&conn, &key, &success(), "ok", None, 100).unwrap();
            assert_eq!(
                get(&conn, &key).unwrap().unwrap().scope.unwrap().owner,
                owner
            );
        }
        assert_eq!(ack(&conn, "owner-a", 1).unwrap(), 1);
        assert!(get(&conn, &key("owner-a")).unwrap().is_none());
        assert!(drop_entry(&conn, &key("owner-b")).unwrap());
        for i in 0..130 {
            let key = key(&format!("plain-{i}"));
            admit(&conn, &key, "digest", None, State::DispatchStarted).unwrap();
            settle(&conn, &key, &success(), "ok", None, 100).unwrap();
            let row = get(&conn, &key).unwrap().unwrap();
            assert!(row.scope.is_none());
            assert!(row.late_entry.is_none());
        }
        assert_eq!(sweep(&conn, 100 + RETENTION_MS - 1).unwrap(), 0);
        assert_eq!(sweep(&conn, 100 + RETENTION_MS).unwrap(), 64);
        assert_eq!(
            conn.query_row("SELECT COUNT(*) FROM call_ledger", [], |r| r
                .get::<_, i64>(0))
                .unwrap(),
            66
        );
        assert_eq!(sweep(&conn, 100 + RETENTION_MS).unwrap(), 64);
        assert_eq!(sweep(&conn, 100 + RETENTION_MS).unwrap(), 2);
    }

    fn answer(found: Withdrawal) -> (Value, Option<String>, bool) {
        match found {
            Withdrawal::Answer {
                body,
                kill_task,
                held_withdrawn,
            } => (
                serde_json::from_slice(&body).unwrap(),
                kill_task,
                held_withdrawn,
            ),
            other => panic!("expected an answer, got {other:?}"),
        }
    }

    fn withdraw_bytes(
        conn: &Connection,
        key: &Key,
        stamp: Option<&ScopeIdentity>,
        now: i64,
    ) -> Vec<u8> {
        match withdraw(conn, key, stamp, now, usize::MAX).unwrap() {
            Withdrawal::Answer { body, .. } => body,
            other => panic!("expected an answer, got {other:?}"),
        }
    }
    #[cfg(test)]
    #[test]
    fn withdraw_answers_follow_the_settlement_table_and_freeze_on_first_withdraw() {
        let conn = database();
        let scope = scope("owner");
        let stamp = Some(&scope);
        let held = Key {
            carrier: "carrier".into(),
            call_key: "held".into(),
        };
        admit(&conn, &held, "digest", stamp, State::Prepared).unwrap();
        let (first, kill, held_withdrawn) =
            answer(withdraw(&conn, &held, stamp, 100, usize::MAX).unwrap());
        assert_eq!(first, json!({"answer": "withdrawn"}));
        assert_eq!((kill, held_withdrawn), (None, true));
        let row = get(&conn, &held).unwrap().unwrap();
        assert_eq!(row.state, State::Settled);
        assert_eq!(
            row.frame.unwrap().body,
            not_started(&held, WITHDRAWN_REASON).body
        );
        let entry: Value = serde_json::from_str(row.late_entry.as_deref().unwrap()).unwrap();
        assert_eq!(
            (entry["kind"].as_str(), entry["reason"].as_str()),
            (Some("not_started"), Some("withdrawn"))
        );
        // A settled row can no longer be authorized or dispatched.
        assert!(!transition(&conn, &held, State::Prepared, State::Authorized).unwrap());
        assert_eq!(
            answer(withdraw(&conn, &held, stamp, 200, usize::MAX).unwrap()),
            (first, None, false)
        );

        // A running shell call: each withdraw names its task to kill until
        // one stores the answer after its kill landed; a withdraw whose kill
        // failed stores nothing, so the next one tries the kill again. After
        // the freeze, later ones return the frozen bytes and kill nothing.
        // Settlement after the freeze does not change the answer.
        let running = Key {
            carrier: "carrier".into(),
            call_key: "running".into(),
        };
        admit(&conn, &running, "digest", stamp, State::DispatchStarted).unwrap();
        link_task(&conn, &running, "task-1").unwrap();
        let (first, kill, held_withdrawn) =
            answer(withdraw(&conn, &running, stamp, 100, usize::MAX).unwrap());
        assert_eq!(
            first,
            json!({"answer": "already_started", "outcome": "unknown"})
        );
        assert_eq!((kill.as_deref(), held_withdrawn), (Some("task-1"), false));
        assert!(get(&conn, &running)
            .unwrap()
            .unwrap()
            .withdraw_answer
            .is_none());
        let (retried, kill, _) = answer(withdraw(&conn, &running, stamp, 100, usize::MAX).unwrap());
        assert_eq!((&retried, kill.as_deref()), (&first, Some("task-1")));
        let first_bytes = withdraw_bytes(&conn, &running, stamp, 100);
        assert_eq!(
            freeze_withdraw_answer(&conn, &running, &first_bytes).unwrap(),
            first_bytes
        );
        // A second kill that lands later keeps the answer stored first.
        assert_eq!(
            freeze_withdraw_answer(&conn, &running, b"later").unwrap(),
            first_bytes
        );
        assert_eq!(
            answer(withdraw(&conn, &running, stamp, 100, usize::MAX).unwrap()),
            (first.clone(), None, false)
        );
        settle(&conn, &running, &success(), "ok", None, 150).unwrap();
        assert_eq!(
            answer(withdraw(&conn, &running, stamp, 200, usize::MAX).unwrap()),
            (first, None, false)
        );

        // A non-shell call at DispatchStarted has no task: nothing is killed.
        let read = Key {
            carrier: "carrier".into(),
            call_key: "read".into(),
        };
        admit(&conn, &read, "digest", stamp, State::DispatchStarted).unwrap();
        assert_eq!(
            answer(withdraw(&conn, &read, stamp, 100, usize::MAX).unwrap()).1,
            None
        );

        // Never-run settlements.
        for (call_key, reason, expected) in [
            (
                "denied",
                "denied",
                json!({"answer": "refused", "reason": "denied"}),
            ),
            (
                "ask-expired",
                "expired",
                json!({"answer": "refused", "reason": "expired"}),
            ),
            (
                "scope-ended",
                "scope_ended",
                json!({"answer": "refused", "reason": "scope_ended"}),
            ),
            (
                "restart",
                "restart_before_dispatch",
                json!({"answer": "withdrawn"}),
            ),
        ] {
            let key = Key {
                carrier: "carrier".into(),
                call_key: call_key.into(),
            };
            admit(&conn, &key, "digest", stamp, State::Prepared).unwrap();
            settle(
                &conn,
                &key,
                &not_started(&key, reason),
                "not_started",
                Some(reason),
                100,
            )
            .unwrap();
            // Expiry before the first withdraw loses nothing of the answer.
            assert_eq!(
                serde_json::from_slice::<Value>(&withdraw_bytes(
                    &conn,
                    &key,
                    stamp,
                    100 + RETENTION_MS
                ))
                .unwrap(),
                expected,
                "{call_key}"
            );
        }

        // Started, end unobserved: already_started unknown, never completed,
        // identically on repeat and after expiry.
        let unknown = Key {
            carrier: "carrier".into(),
            call_key: "unknown".into(),
        };
        admit(&conn, &unknown, "digest", stamp, State::DispatchStarted).unwrap();
        recover(&conn).unwrap();
        let first = withdraw_bytes(&conn, &unknown, stamp, 100);
        assert_eq!(
            serde_json::from_slice::<Value>(&first).unwrap(),
            json!({"answer": "already_started", "outcome": "unknown"})
        );
        assert_eq!(
            withdraw_bytes(&conn, &unknown, stamp, now_ms() + RETENTION_MS),
            first
        );

        // Ran: completed with the recorded reply, frozen across expiry.
        let ran = Key {
            carrier: "carrier".into(),
            call_key: "ran".into(),
        };
        admit(&conn, &ran, "digest", stamp, State::DispatchStarted).unwrap();
        settle(&conn, &ran, &success(), "ok", None, 100).unwrap();
        let first = withdraw_bytes(&conn, &ran, stamp, 100);
        assert_eq!(
            serde_json::from_slice::<Value>(&first).unwrap(),
            json!({"answer": "completed", "result": serde_json::from_slice::<Value>(&success().body).unwrap(), "result_retained": true})
        );
        assert_eq!(
            withdraw_bytes(&conn, &ran, stamp, 100 + RETENTION_MS),
            first
        );
        assert_eq!(
            get(&conn, &ran).unwrap().unwrap().frame.unwrap().body,
            not_retained(&ran, "ok").body
        );

        // Ran, first withdrawn after expiry: the expired form is frozen.
        let late = Key {
            carrier: "carrier".into(),
            call_key: "late".into(),
        };
        admit(&conn, &late, "digest", stamp, State::DispatchStarted).unwrap();
        settle(&conn, &late, &success(), "ok", None, 100).unwrap();
        let first = withdraw_bytes(&conn, &late, stamp, 100 + RETENTION_MS);
        assert_eq!(
            serde_json::from_slice::<Value>(&first).unwrap(),
            json!({"answer": "completed", "outcome": "ok", "result_retained": false})
        );
        assert_eq!(
            withdraw_bytes(&conn, &late, stamp, 200 + RETENTION_MS),
            first
        );

        // No record, and a record under another scope: neither freezes.
        let missing = Key {
            carrier: "carrier".into(),
            call_key: "missing".into(),
        };
        assert_eq!(
            withdraw(&conn, &missing, stamp, 100, usize::MAX).unwrap(),
            Withdrawal::UnknownCall
        );
        let elsewhere = Key {
            carrier: "carrier".into(),
            call_key: "elsewhere".into(),
        };
        admit(&conn, &elsewhere, "digest", stamp, State::Prepared).unwrap();
        let other_scope = ScopeIdentity {
            scope_ref: "other".into(),
            ..scope.clone()
        };
        assert_eq!(
            withdraw(&conn, &elsewhere, Some(&other_scope), 100, usize::MAX).unwrap(),
            Withdrawal::NotPermitted
        );
        assert_eq!(
            withdraw(&conn, &elsewhere, None, 100, usize::MAX).unwrap(),
            Withdrawal::NotPermitted
        );
        let row = get(&conn, &elsewhere).unwrap().unwrap();
        assert_eq!(row.state, State::Prepared);
        assert!(row.withdraw_answer.is_none());
    }
    #[cfg(test)]
    #[test]
    fn a_completed_answer_too_large_for_one_frame_is_reduced_with_its_row() {
        let conn = database();
        let scope = scope("owner");
        let key = key("carrier");
        admit(&conn, &key, "digest", Some(&scope), State::DispatchStarted).unwrap();
        settle(&conn, &key, &success(), "ok", None, 100).unwrap();
        let limit = answer_bytes(&settled_answer(&get(&conn, &key).unwrap().unwrap())).len() - 1;
        let first = match withdraw(&conn, &key, Some(&scope), 100, limit).unwrap() {
            Withdrawal::Answer { body, .. } => body,
            other => panic!("{other:?}"),
        };
        assert_eq!(
            serde_json::from_slice::<Value>(&first).unwrap(),
            json!({"answer": "completed", "outcome": "ok", "result_retained": false})
        );
        let row = get(&conn, &key).unwrap().unwrap();
        assert_eq!(row.frame.unwrap().body, not_retained(&key, "ok").body);
        let entry: Value = serde_json::from_str(row.late_entry.as_deref().unwrap()).unwrap();
        assert_eq!(
            (
                entry["kind"].as_str(),
                entry["reduced"].as_bool(),
                entry["outcome"].as_str()
            ),
            (Some("result"), Some(true), Some("ok"))
        );
        assert!(entry.get("result").is_none());
    }

    pub fn page(
        conn: &Connection,
        custodian: &str,
        since: Option<u64>,
        limit: Option<u32>,
        now: i64,
        max_body: usize,
    ) -> Value {
        let since = since.map(|seq| Cursor {
            provider_incarnation: "incarnation".into(),
            seq,
        });
        serde_json::from_slice(
            &late_results(
                conn,
                custodian,
                "incarnation",
                since.as_ref(),
                limit,
                now,
                max_body,
            )
            .unwrap()
            .unwrap(),
        )
        .unwrap()
    }
    #[cfg(test)]
    #[test]
    fn late_results_recovery_drops_only_unlinked_expired_legacy_custody() {
        let conn = database();
        conn.execute_batch("PRAGMA foreign_keys=ON").unwrap();
        let scope = scope("owner");
        let now = now_ms();
        let old = now - RETENTION_MS;
        let make = |call_key: String, legacy: bool, expired: bool, linked: bool| {
            let key = Key {
                carrier: "carrier".into(),
                call_key,
            };
            admit(&conn, &key, "digest", Some(&scope), State::DispatchStarted).unwrap();
            if legacy {
                conn.execute(
                    "UPDATE call_ledger SET custodian=owner WHERE carrier=?1 AND call_key=?2",
                    params![key.carrier, key.call_key],
                )
                .unwrap();
            }
            if linked {
                // Even a retired update retains its parent for deduplication.
                conn.execute(
                    "INSERT INTO call_ledger_updates
                     (carrier,call_key,approval_key,ordinal,custodian,seq,event_id,settled_at)
                     VALUES (?1,?2,'approval',1,'owner',1,'retired-update',?3)",
                    params![key.carrier, key.call_key, old],
                )
                .unwrap();
            }
            assert!(settle(
                &conn,
                &key,
                &success(),
                "ok",
                None,
                if expired { old } else { now },
            )
            .unwrap());
            if expired {
                reduce_expired(&conn, &key, now).unwrap();
            }
            key
        };
        let expired_legacy: Vec<_> = (0..=SWEEP_BATCH)
            .map(|i| make(format!("legacy-{i}"), true, true, false))
            .collect();
        let own_expired = make("carrier-expired".into(), false, true, false);
        let legacy_live = make("legacy-live".into(), true, false, false);
        let legacy_linked = make("legacy-linked".into(), true, true, true);
        let carrier_before = page(&conn, "carrier", None, None, now, usize::MAX);
        let owner_before = head_seq(&conn, "owner").unwrap();

        recover(&conn).unwrap();

        for key in expired_legacy {
            assert!(get(&conn, &key).unwrap().is_none(), "{}", key.call_key);
        }
        assert_eq!(head_seq(&conn, "owner").unwrap(), owner_before);
        assert_eq!(
            page(&conn, "carrier", None, None, now, usize::MAX),
            carrier_before
        );
        assert_eq!(
            carrier_before["entries"][0]["call_key"],
            own_expired.call_key
        );
        assert_eq!(carrier_before["entries"][0]["kind"], "expired");
        let owner_page = page(&conn, "owner", None, None, now, usize::MAX);
        assert_eq!(owner_page["entries"].as_array().unwrap().len(), 2);
        assert_eq!(owner_page["entries"][0]["call_key"], legacy_live.call_key);
        assert_eq!(owner_page["entries"][0]["kind"], "result");
        assert_eq!(owner_page["entries"][1]["call_key"], legacy_linked.call_key);
        assert_eq!(owner_page["entries"][1]["kind"], "expired");
        let child: Option<String> = conn
            .query_row(
                "SELECT entry FROM call_ledger_updates WHERE event_id='retired-update'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(child, None);
    }

    #[test]
    fn every_settlement_yields_its_late_entry_once_and_only_to_the_carrier() {
        let conn = database();
        let scope = scope("owner");
        let stamp = Some(&scope);
        let make = |call_key: &str, state| {
            let key = Key {
                carrier: "carrier".into(),
                call_key: call_key.into(),
            };
            admit(&conn, &key, "digest", stamp, state).unwrap();
            key
        };
        // Recovery also sweeps against the wall clock, so settle at it.
        let now = now_ms();
        let ran = make("ran", State::DispatchStarted);
        settle(&conn, &ran, &success(), "ok", None, now).unwrap();
        let expired = make("expired", State::DispatchStarted);
        settle(&conn, &expired, &success(), "ok", None, now).unwrap();
        let withdrawn = make("withdrawn", State::Prepared);
        withdraw(&conn, &withdrawn, stamp, now, usize::MAX).unwrap();
        for reason in ["denied", "expired"] {
            let key = make(&format!("ask-{reason}"), State::Prepared);
            settle(
                &conn,
                &key,
                &success(),
                "bash_denied_untrusted",
                Some(reason),
                now,
            )
            .unwrap();
        }
        make("restart", State::Authorized);
        make("unobserved", State::DispatchStarted);
        recover(&conn).unwrap();
        // One result settled a retention period ago; everything else is fresh.
        conn.execute(
            "UPDATE call_ledger SET settled_at=?1 WHERE call_key='expired'",
            [now - RETENTION_MS],
        )
        .unwrap();
        let reply = page(&conn, "carrier", None, None, now, usize::MAX);
        assert_eq!(reply["more"], false);
        let mut seen: Vec<(String, String, Option<String>, Option<bool>)> = reply["entries"]
            .as_array()
            .unwrap()
            .iter()
            .map(|entry| {
                assert_eq!(entry["custodian"], "carrier");
                assert_eq!(entry["owner"], "owner");
                (
                    entry["call_key"].as_str().unwrap().to_owned(),
                    entry["kind"].as_str().unwrap().to_owned(),
                    entry["reason"].as_str().map(str::to_owned),
                    entry["reduced"].as_bool(),
                )
            })
            .collect();
        seen.sort();
        let s = |value: &str| value.to_owned();
        assert_eq!(
            seen,
            vec![
                (
                    s("ask-denied"),
                    s("not_started"),
                    Some(s("denied")),
                    Some(false)
                ),
                (
                    s("ask-expired"),
                    s("not_started"),
                    Some(s("expired")),
                    Some(false)
                ),
                (s("expired"), s("expired"), None, Some(true)),
                (s("ran"), s("result"), None, Some(false)),
                (
                    s("restart"),
                    s("not_started"),
                    Some(s("restart_before_dispatch")),
                    Some(false)
                ),
                (s("unobserved"), s("result"), None, Some(true)),
                (
                    s("withdrawn"),
                    s("not_started"),
                    Some(s("withdrawn")),
                    Some(false)
                ),
            ]
        );
        let unobserved = reply["entries"]
            .as_array()
            .unwrap()
            .iter()
            .find(|e| e["call_key"] == "unobserved")
            .unwrap();
        assert_eq!(unobserved["outcome"], "unknown");
        // Late entries go only to the carrier; the scope's owner cannot collect them.
        assert_eq!(
            page(&conn, "owner", None, None, now, usize::MAX)["entries"],
            json!([])
        );
        // Reading on from the cursor returns nothing again; acking drops all.
        let cursor = reply["cursor"]["seq"].as_u64().unwrap();
        assert_eq!(
            page(&conn, "carrier", Some(cursor), None, now, usize::MAX)["entries"],
            json!([])
        );
        let through = Cursor {
            provider_incarnation: "incarnation".into(),
            seq: cursor,
        };
        assert_eq!(
            ack_through(&conn, "carrier", "incarnation", &through)
                .unwrap()
                .unwrap(),
            7
        );
        assert_eq!(
            page(&conn, "carrier", None, None, now, usize::MAX)["entries"],
            json!([])
        );
    }
    #[cfg(test)]
    #[test]
    fn late_results_pages_stop_at_the_frame_limit_and_reduce_an_oversized_entry() {
        let conn = database();
        let scope = scope("owner");
        let big = |n: usize| RecordedFrame {
            ty: FrameType::Response,
            body: serde_json::to_vec(
                &json!({"isError": false, "content": [{"type": "text", "text": "x".repeat(n)}]}),
            )
            .unwrap(),
        };
        for (call_key, size) in [("a", 300), ("b", 300), ("c", 5_000)] {
            let key = Key {
                carrier: "carrier".into(),
                call_key: call_key.into(),
            };
            admit(&conn, &key, "digest", Some(&scope), State::DispatchStarted).unwrap();
            settle(&conn, &key, &big(size), "ok", None, 100).unwrap();
        }
        let full = page(&conn, "carrier", None, None, 100, usize::MAX);
        let encoded = |value: &Value| serde_json::to_vec(value).unwrap().len();
        let one = page(&conn, "carrier", None, Some(1), 100, usize::MAX);
        assert_eq!(one["more"], true);
        let limit = encoded(&one) + 100;
        // `a` fits, `a` and `b` together do not: the page stops before `b`.
        let first = page(&conn, "carrier", None, None, 100, limit);
        assert_eq!(first["more"], true);
        assert_eq!(first["entries"].as_array().unwrap().len(), 1);
        assert_eq!(first["entries"][0]["call_key"], "a");
        assert!(encoded(&first) <= limit);
        let cursor = first["cursor"]["seq"].as_u64();
        let second = page(&conn, "carrier", cursor, None, 100, limit);
        assert_eq!(second["entries"][0]["call_key"], "b");
        assert_eq!(second["more"], true);
        // Entry `c` exceeds the limit on its own: it is served with its
        // `result` replaced by `outcome` (`reduced: true`), and its ledger row
        // keeps only the outcome too.
        let third = page(
            &conn,
            "carrier",
            second["cursor"]["seq"].as_u64(),
            None,
            100,
            limit,
        );
        assert_eq!(third["more"], false);
        let entry = &third["entries"][0];
        assert_eq!(
            (
                entry["call_key"].as_str(),
                entry["kind"].as_str(),
                entry["reduced"].as_bool(),
                entry["outcome"].as_str()
            ),
            (Some("c"), Some("result"), Some(true), Some("ok"))
        );
        assert!(entry.get("result").is_none());
        assert!(full["entries"][2].get("result").is_some());
        let c = Key {
            carrier: "carrier".into(),
            call_key: "c".into(),
        };
        assert_eq!(
            get(&conn, &c).unwrap().unwrap().frame.unwrap().body,
            not_retained(&c, "ok").body
        );
    }

    #[cfg(test)]
    #[test]
    fn late_results_refuse_foreign_and_future_cursors_and_bound_retention() {
        let conn = database();
        let scope = scope("owner");
        for i in 0..UNACKED_RESULTS_MAX + 2 {
            let key = Key {
                carrier: "carrier".into(),
                call_key: format!("k{i}"),
            };
            admit(&conn, &key, "digest", Some(&scope), State::DispatchStarted).unwrap();
            settle(&conn, &key, &success(), "ok", None, 100).unwrap();
        }
        // The two oldest unacked results were dropped, rows included.
        assert!(get(
            &conn,
            &Key {
                carrier: "carrier".into(),
                call_key: "k0".into()
            }
        )
        .unwrap()
        .is_none());
        assert!(get(
            &conn,
            &Key {
                carrier: "carrier".into(),
                call_key: "k1".into()
            }
        )
        .unwrap()
        .is_none());
        assert!(get(
            &conn,
            &Key {
                carrier: "carrier".into(),
                call_key: "k2".into()
            }
        )
        .unwrap()
        .is_some());
        let head = (UNACKED_RESULTS_MAX + 2) as u64;
        for (incarnation, seq) in [("another", 1), ("incarnation", head + 1)] {
            let since = Cursor {
                provider_incarnation: incarnation.into(),
                seq,
            };
            let refused = late_results(
                &conn,
                "carrier",
                "incarnation",
                Some(&since),
                None,
                100,
                usize::MAX,
            )
            .unwrap()
            .unwrap_err();
            assert_eq!(refused.code, "cursor_incarnation_changed");
            assert_eq!(
                ack_through(&conn, "carrier", "incarnation", &since)
                    .unwrap()
                    .unwrap_err()
                    .code,
                "cursor_incarnation_changed"
            );
        }
        let first = page(&conn, "carrier", None, None, 100, usize::MAX);
        assert_eq!(
            first["entries"].as_array().unwrap().len(),
            LATE_RESULTS_PAGE_MAX as usize
        );
        assert_eq!(first["entries"][0]["call_key"], "k2");
        assert_eq!(first["more"], true);
        // Entries past retention are served as expired, bounded per owner.
        let expired = page(
            &conn,
            "carrier",
            None,
            Some(1),
            100 + RETENTION_MS,
            usize::MAX,
        );
        assert_eq!(expired["entries"][0]["kind"], "expired");
    }

    fn text_result(text: &str) -> RecordedFrame {
        RecordedFrame {
            ty: FrameType::Response,
            body: serde_json::to_vec(&json!({
                "isError": false,
                "content": [{"type": "text", "text": text}],
            }))
            .unwrap(),
        }
    }

    /// Pad characters that add exactly one overflow page to a settled row. A
    /// result's text is stored twice, in the recorded body and in the late
    /// entry, and an overflow page of a 4096-byte database page holds 4092
    /// bytes. Rows whose sizes differ by whole overflow pages keep identical
    /// bytes on their table page, so ledgers built with such pads have the
    /// same tree shape and differ only in each result's overflow chain.
    const PAD_PER_OVERFLOW_PAGE: usize = 2046;

    /// Builds an on-disk ledger for the custodian `owner`: `expired` expired
    /// entries with the oldest seqs, then `results` unexpired results that
    /// each carry `text`. The rows are copies of rows that `settle` and
    /// `reduce_expired` wrote. Returns how many overflow pages the ledger
    /// table uses.
    fn build_ledger_file(
        path: &std::path::Path,
        results: usize,
        expired: usize,
        text: &str,
    ) -> i64 {
        let conn = crate::db::open(path).unwrap();
        let page_size: i64 = conn
            .query_row("PRAGMA page_size", [], |row| row.get(0))
            .unwrap();
        assert_eq!(
            page_size, 4096,
            "PAD_PER_OVERFLOW_PAGE assumes 4096-byte pages"
        );
        // The templates belong to another custodian, so they never count
        // against the bounds of `owner`.
        let template = scope("template");
        for name in ["template-result", "template-expired"] {
            admit(
                &conn,
                &key(name),
                "digest",
                Some(&template),
                State::DispatchStarted,
            )
            .unwrap();
        }
        settle(
            &conn,
            &key("template-result"),
            &text_result(text),
            "ok",
            None,
            100,
        )
        .unwrap();
        settle(&conn, &key("template-expired"), &success(), "ok", None, 100).unwrap();
        reduce_expired(&conn, &key("template-expired"), 100 + RETENTION_MS).unwrap();
        for (template, prefix, first_seq, count) in [
            ("template-expired", "expired-", 0, expired),
            ("template-result", "result-", expired, results),
        ] {
            if count == 0 {
                continue;
            }
            conn.execute(
                "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM n WHERE i<?4)
                 INSERT INTO call_ledger(carrier,call_key,digest,state,owner,scope_ref,scope_epoch,
                     custodian,frame_type,frame_body,outcome,event_id,settled_at,seq,late_entry)
                 SELECT 'carrier',?2||i,digest,state,'owner',scope_ref,scope_epoch,'owner',
                     frame_type,frame_body,outcome,?2||i,settled_at,?3+i,late_entry
                 FROM call_ledger, n WHERE carrier=?1",
                params![template, prefix, first_seq as i64, count as i64],
            )
            .unwrap();
        }
        conn.execute(
            "INSERT INTO call_ledger_ack(custodian,last_seq) VALUES ('owner',?1)",
            [(expired + results) as i64],
        )
        .unwrap();
        conn.query_row(
            "SELECT count(*) FROM dbstat WHERE name='call_ledger' AND pagetype='overflow'",
            [],
            |row| row.get(0),
        )
        .unwrap()
    }

    #[derive(Debug)]
    struct SettleCost {
        /// Pages the settle pulled from the database file.
        pages_read: i32,
        /// Late entries of kind `result` that SQL parsed during the settle.
        result_entries_parsed: usize,
    }

    /// Settles one more result for `owner` on a fresh connection to `path`,
    /// whose page cache starts empty, and reports what that settle read.
    fn cold_settle_cost(path: &std::path::Path) -> SettleCost {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let conn = crate::db::open(path).unwrap();
        // Large enough that no page is evicted and read a second time.
        conn.pragma_update(None, "cache_size", -262_144).unwrap();
        // An application function overrides SQLite's built-in json_extract
        // on this connection, so every entry SQL parses is counted here.
        let parsed = std::sync::Arc::new(AtomicUsize::new(0));
        let counter = parsed.clone();
        conn.create_scalar_function(
            "json_extract",
            2,
            rusqlite::functions::FunctionFlags::SQLITE_UTF8
                | rusqlite::functions::FunctionFlags::SQLITE_DETERMINISTIC,
            move |ctx| {
                let entry: String = ctx.get(0)?;
                let path: String = ctx.get(1)?;
                let member = path
                    .strip_prefix("$.")
                    .expect("the ledger reads top-level members");
                let value: Value = serde_json::from_str(&entry)
                    .map_err(|error| rusqlite::Error::UserFunctionError(Box::new(error)))?;
                let found = value.get(member).cloned().unwrap_or(Value::Null);
                if member == "kind" && found == "result" {
                    counter.fetch_add(1, Ordering::SeqCst);
                }
                Ok(found.as_str().map(str::to_owned))
            },
        )
        .unwrap();
        let kind: String = conn
            .query_row(
                r#"SELECT json_extract('{"kind":"result"}','$.kind')"#,
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(kind, "result");
        assert_eq!(
            parsed.swap(0, Ordering::SeqCst),
            1,
            "SQL must call the counting json_extract"
        );
        let next = Key {
            carrier: "owner".into(),
            call_key: "next".into(),
        };
        admit(
            &conn,
            &next,
            "digest",
            Some(&scope("owner")),
            State::DispatchStarted,
        )
        .unwrap();
        let cache_misses = |reset: bool| {
            let (mut current, mut highwater) = (0, 0);
            let status = unsafe {
                rusqlite::ffi::sqlite3_db_status(
                    conn.handle(),
                    rusqlite::ffi::SQLITE_DBSTATUS_CACHE_MISS,
                    &mut current,
                    &mut highwater,
                    i32::from(reset),
                )
            };
            assert_eq!(status, rusqlite::ffi::SQLITE_OK);
            current
        };
        cache_misses(true);
        settle(&conn, &next, &success(), "ok", None, 100).unwrap();
        SettleCost {
            pages_read: cache_misses(false),
            result_entries_parsed: parsed.load(Ordering::SeqCst),
        }
    }
    #[cfg(any(test, feature = "test-support"))]
    /// A settle enforces the retention bound over all of the session's late
    /// entries. Its reads must not depend on how large the stored results
    /// are: each unexpired result here is either about 8 KB or 18 KB, and the
    /// settle must read exactly the same pages and parse none of them.
    #[test]
    fn settle_cost_does_not_depend_on_the_size_of_stored_results() {
        const RESULTS: usize = 200;
        // Keeps every result's body and entry above 8,185 bytes, so their
        // length prefixes in the row header have the same width in both sizes.
        const SMALL_PAD: usize = 8_300;
        const ADDED_PAGES: usize = 5;
        let dir = tempfile::tempdir().unwrap();
        // Fewer rows than the bound, then more: expired entries aren't counted
        // as results, but the settle has to look at them to know that.
        for expired in [0, EXPIRED_ENTRIES_MAX + 1] {
            let mut measured = Vec::new();
            for (size, pad) in [
                ("small", SMALL_PAD),
                ("large", SMALL_PAD + ADDED_PAGES * PAD_PER_OVERFLOW_PAGE),
            ] {
                let path = dir.path().join(format!("{size}-{expired}.db"));
                let overflow_pages = build_ledger_file(&path, RESULTS, expired, &"x".repeat(pad));
                let cost = cold_settle_cost(&path);
                let conn = crate::db::open(&path).unwrap();
                let owner_rows: usize = conn
                    .query_row(
                        "SELECT count(*) FROM call_ledger WHERE custodian='owner'",
                        [],
                        |row| read_usize(row, 0),
                    )
                    .unwrap();
                assert_eq!(
                    owner_rows,
                    RESULTS + 1 + expired,
                    "{size}: the settle kept every row"
                );
                measured.push((overflow_pages, cost));
            }
            let [(small_overflow, small), (large_overflow, large)] = &measured[..] else {
                unreachable!()
            };
            // Every result row, the template included, really is larger.
            assert_eq!(
                large_overflow - small_overflow,
                ((RESULTS + 1) * ADDED_PAGES) as i64
            );
            assert_eq!(
                (small.result_entries_parsed, large.result_entries_parsed),
                (0, 0),
                "a settle parsed stored result entries ({expired} expired)"
            );
            assert_eq!(
                small.pages_read, large.pages_read,
                "settle page reads grew with the size of stored results ({expired} expired): {small:?} vs {large:?}"
            );
        }
    }

    #[cfg(test)]
    #[test]
    fn a_busy_session_drops_only_its_own_results() {
        let conn = database();
        let session = |name: &str| ScopeIdentity {
            scope_ref: name.into(),
            ..scope("owner")
        };
        let key = |name: &str| Key {
            carrier: "carrier".into(),
            call_key: name.into(),
        };
        let settle_in = |name: &str, session: &ScopeIdentity| {
            admit(
                &conn,
                &key(name),
                "digest",
                Some(session),
                State::DispatchStarted,
            )
            .unwrap();
            settle(&conn, &key(name), &success(), "ok", None, 100).unwrap();
        };
        settle_in("waiting", &session("quiet"));
        for index in 0..UNACKED_RESULTS_MAX + 1 {
            settle_in(&format!("busy-{index}"), &session("busy"));
        }
        assert!(get(&conn, &key("waiting")).unwrap().is_some());
        assert!(get(&conn, &key("busy-0")).unwrap().is_none());
        assert!(get(&conn, &key("busy-1")).unwrap().is_some());
        let first = page(&conn, "carrier", None, None, 100, usize::MAX);
        assert_eq!(first["entries"][0]["call_key"], "waiting");
    }

    #[cfg(test)]
    #[test]
    fn an_old_result_keeps_its_outcome_when_its_content_goes() {
        let conn = database();
        let key = |index: usize| Key {
            carrier: "carrier".into(),
            call_key: format!("k{index}"),
        };
        for index in 0..4 {
            admit(
                &conn,
                &key(index),
                "digest",
                Some(&scope("owner")),
                State::DispatchStarted,
            )
            .unwrap();
            settle(&conn, &key(index), &success(), "ok", None, 100).unwrap();
        }
        for _ in 0..2 {
            reduce_old_payloads(&conn, "carrier", 2).unwrap();
            let entries = page(&conn, "carrier", None, None, 100, usize::MAX)["entries"].clone();
            let content: Vec<_> = (0..4)
                .map(|index| {
                    (
                        entries[index].get("result").is_some(),
                        &entries[index]["outcome"],
                    )
                })
                .collect();
            let gone = (false, &json!("ok"));
            assert_eq!(
                content,
                [gone, gone, (true, &Value::Null), (true, &Value::Null)]
            );
        }
    }

    /// The retention query every settle ran before the bounds stopped parsing
    /// result entries. The test below checks that the current enforcement
    /// drops exactly the rows this query drops.
    fn drop_over_bounds_by_parsing_every_entry(conn: &Connection, custodian: &str) {
        for (expired, max) in [(false, UNACKED_RESULTS_MAX), (true, EXPIRED_ENTRIES_MAX)] {
            conn.execute(
                "DELETE FROM call_ledger WHERE rowid IN (SELECT rowid FROM call_ledger
                    WHERE custodian=?1 AND late_entry IS NOT NULL
                    AND (json_extract(late_entry,'$.kind')='expired')=?2
                    ORDER BY seq DESC LIMIT -1 OFFSET ?3)",
                params![custodian, expired, max as i64],
            )
            .unwrap();
        }
    }
    #[cfg(test)]
    #[test]
    fn retention_bounds_drop_the_rows_that_parsing_every_entry_drops() {
        let build = || {
            let conn = database();
            for (owner, rows) in [("owner", 2_600), ("other", 40)] {
                for seq in 1..=rows {
                    let key = Key {
                        carrier: "carrier".into(),
                        call_key: format!("{owner}-{seq}"),
                    };
                    // Expired entries interleave with unexpired results,
                    // results reduced to their outcome and calls that never
                    // started; the last two are error frames like expired ones.
                    let (kind, frame) = match seq % 13 {
                        0..=5 => ("expired", not_retained(&key, "ok")),
                        6 | 7 => ("not_started", not_started(&key, "denied")),
                        8 => ("result", not_retained(&key, "ok")),
                        _ => ("result", success()),
                    };
                    let entry = json!({"kind": kind, "owner": owner, "ref": "same-ref",
                        "scope_epoch": 7, "custodian": owner, "call_key": key.call_key,
                        "event_id": key.call_key, "settled_at": 100});
                    conn.execute(
                        "INSERT INTO call_ledger(carrier,call_key,digest,state,owner,scope_ref,
                            scope_epoch,custodian,frame_type,frame_body,outcome,event_id,
                            settled_at,seq,late_entry)
                         VALUES (?1,?2,'digest','Settled',?3,'same-ref',7,?3,?4,?5,'ok',?2,100,?6,?7)",
                        params![
                            key.carrier,
                            key.call_key,
                            owner,
                            frame.type_name(),
                            frame.body,
                            seq,
                            entry.to_string()
                        ],
                    )
                    .unwrap();
                }
            }
            // A running call has no late entry and counts against neither bound.
            admit(
                &conn,
                &key("running"),
                "digest",
                Some(&scope("owner")),
                State::DispatchStarted,
            )
            .unwrap();
            conn
        };
        let remaining = |conn: &Connection| -> Vec<(String, String)> {
            let mut stmt = conn
                .prepare("SELECT carrier,call_key FROM call_ledger ORDER BY rowid")
                .unwrap();
            let rows = stmt
                .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
                .unwrap();
            rows.collect::<rusqlite::Result<_>>().unwrap()
        };
        let expected = build();
        drop_over_bounds_by_parsing_every_entry(&expected, "owner");
        let actual = build();
        enforce_retention_bounds(&actual, "owner", &scope("owner")).unwrap();
        drop_expired_entries_over_bound(&actual, "owner").unwrap();
        assert_eq!(remaining(&actual), remaining(&expected));
        // Both bounds were exceeded, so the comparison covers each of them.
        let kept: Vec<(bool, usize)> = {
            let mut stmt = actual
                .prepare(
                    "SELECT json_extract(late_entry,'$.kind')='expired', count(*) FROM call_ledger
                     WHERE custodian='owner' AND late_entry IS NOT NULL GROUP BY 1 ORDER BY 1",
                )
                .unwrap();
            let rows = stmt
                .query_map([], |row| Ok((row.get(0)?, read_usize(row, 1)?)))
                .unwrap();
            rows.collect::<rusqlite::Result<_>>().unwrap()
        };
        assert_eq!(
            kept,
            [(false, UNACKED_RESULTS_MAX), (true, EXPIRED_ENTRIES_MAX)]
        );
        assert!(get(&actual, &key("running")).unwrap().is_some());
    }
    /// Held updates share the numbers of the results, so the bound can move by
    /// several numbers between two results. None of them may be passed over.
    #[test]
    fn every_result_past_the_bound_keeps_only_its_outcome() {
        const KEPT: usize = 5;
        let conn = database();
        let mut last = 0;
        for call in 0..30 {
            last += 1 + call % 4;
            let key = key(&format!("call-{call}"));
            let entry = json!({"kind": "result", "result": {"content": "long"}});
            conn.execute(
                "INSERT INTO call_ledger(carrier,call_key,digest,state,owner,scope_ref,scope_epoch,
                     custodian,frame_type,frame_body,outcome,event_id,settled_at,seq,late_entry)
                 VALUES (?1,?2,'digest','Settled','owner','ref',7,'owner','Response',x'7b7d','ok',?2,100,?3,?4)",
                params![key.carrier, key.call_key, last, entry.to_string()],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO call_ledger_ack(custodian,last_seq) VALUES ('owner',?1)
                 ON CONFLICT(custodian) DO UPDATE SET last_seq=?1",
                [last],
            )
            .unwrap();
            reduce_old_payloads(&conn, "owner", KEPT).unwrap();
            let count = |condition: &str| -> i64 {
                conn.query_row(
                    &format!("SELECT count(*) FROM call_ledger WHERE {condition}"),
                    [last - KEPT as i64],
                    |row| row.get(0),
                )
                .unwrap()
            };
            let reduced = "json_extract(late_entry,'$.reduced') AND json_extract(late_entry,'$.outcome')='ok'";
            assert_eq!(
                count(&format!("seq <= ?1 AND NOT coalesce({reduced},0)")),
                0
            );
            assert_eq!(count(&format!("seq > ?1 AND coalesce({reduced},0)")), 0);
        }
    }
}

#[cfg(test)]
#[path = "call_ledger_held_release_tests.rs"]
mod held_release_tests;

#[cfg(test)]
#[path = "call_ledger_late_page_tests.rs"]
mod late_page_tests;

#[cfg(test)]
#[path = "call_ledger_display_tests.rs"]
mod harness_display_tests;

#[cfg(test)]
#[path = "call_ledger_call_cost_tests.rs"]
mod call_cost_tests;
