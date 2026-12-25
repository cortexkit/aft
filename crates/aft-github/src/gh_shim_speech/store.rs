//! Durable speech state. History/task JSON cannot recreate these associations.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::time::{Duration, Instant};

use rusqlite::{params, OptionalExtension, Transaction, TransactionBehavior};

use crate::gh_shim_speech::model::{
    AuthorityRecord, ExecutionSeal, LaunchAuthority, PolicySnapshot,
};
use crate::gh_shim_speech::{Code, Refusal};

use crate::db::access_grants::ScopeKey;
use crate::db::file_identity::{self, FileIdentity};
use crate::db::gh_speech::{self as rows, AuthorityRow, ScopeEndRow};
use crate::db::TrackedConnection;
use crate::db::{DbGuard, DbMutex};
use crate::gh_shim_speech::scope::ValidatedEnd;

mod legacy_dispatch;
#[cfg(test)]
pub(crate) use legacy_dispatch::LegacyDispatchStatus;

#[derive(Clone, Debug)]
#[doc(hidden)]
pub struct Store {
    path: PathBuf,
    anchor: Arc<OnceLock<Arc<Anchor>>>,
}

/// The idle connection that all stores of one database file share.
#[derive(Debug)]
struct Anchor {
    /// The file the connection has open, if the system could name it.
    identity: Option<FileIdentity>,
    connection: DbMutex,
}

/// The connection of one short step: the shared idle one, or one of its own.
#[derive(Debug)]
enum StepConnection<'a> {
    Shared(DbGuard<'a>),
    Own(TrackedConnection),
}

impl std::ops::Deref for StepConnection<'_> {
    type Target = TrackedConnection;

    fn deref(&self) -> &TrackedConnection {
        match self {
            Self::Shared(conn) => conn,
            Self::Own(conn) => conn,
        }
    }
}

impl std::ops::DerefMut for StepConnection<'_> {
    fn deref_mut(&mut self) -> &mut TrackedConnection {
        match self {
            Self::Shared(conn) => conn,
            Self::Own(conn) => conn,
        }
    }
}

#[derive(Eq, Hash, PartialEq)]
enum AnchorKey {
    File(FileIdentity),
    Path(PathBuf),
}

static ANCHORS: OnceLock<Mutex<HashMap<AnchorKey, Weak<Anchor>>>> = OnceLock::new();

#[path = "store_types.rs"]
pub(crate) mod store_types;
pub(crate) use store_types::{GateError, StoredAuthority};
fn unavailable(site: &str, check: &str, identifiers: serde_json::Value) -> Refusal {
    crate::gh_shim_speech::snapshot_invalid(site, check, identifiers)
}

fn db_error(error: rusqlite::Error) -> Refusal {
    if crate::db::is_busy_error(&error) {
        Refusal::new(Code::AuthorityUnavailable, "storage_busy")
    } else {
        unavailable(
            "db::gh_speech::db_error",
            "database_operation",
            serde_json::json!({"sqlite_code": format!("{:?}", error.sqlite_error_code())}),
        )
    }
}

// Keep storage diagnostics separate from refusals so the revocation worker can
// report a persistent failure without warning on every failed write.
#[derive(Debug)]
pub(super) enum StorageError {
    Sqlite(rusqlite::Error),
    JournalNotWal,
    SchemaTooOld(u32),
}

impl From<rusqlite::Error> for StorageError {
    fn from(error: rusqlite::Error) -> Self {
        Self::Sqlite(error)
    }
}

impl StorageError {
    pub(super) fn refusal(&self) -> Refusal {
        let reason = match self {
            Self::Sqlite(error) if crate::db::is_busy_error(error) => "storage_busy",
            _ => "snapshot_invalid",
        };
        Refusal::new(Code::AuthorityUnavailable, reason)
    }

    fn logged_refusal(self) -> Refusal {
        match self {
            Self::Sqlite(error) => db_error(error),
            Self::JournalNotWal => unavailable(
                "db::gh_speech::connect",
                "journal_not_wal",
                serde_json::json!({}),
            ),
            Self::SchemaTooOld(schema) => unavailable(
                "db::gh_speech::connect",
                "schema_too_old",
                serde_json::json!({"schema": schema}),
            ),
        }
    }
}

impl std::fmt::Display for StorageError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Sqlite(error) if crate::db::is_busy_error(error) => f.write_str("storage_busy"),
            Self::Sqlite(error) => {
                write!(f, "database_operation ({:?})", error.sqlite_error_code())
            }
            Self::JournalNotWal => f.write_str("journal_not_wal"),
            Self::SchemaTooOld(schema) => write!(f, "schema_too_old ({schema})"),
        }
    }
}

fn encode_record(record: &AuthorityRecord) -> serde_json::Result<(String, Vec<u8>)> {
    let text = serde_json::to_string(record)?;
    let hash = blake3::hash(text.as_bytes()).as_bytes().to_vec();
    Ok((text, hash))
}

fn encoded(record: &AuthorityRecord) -> Result<(String, Vec<u8>), Refusal> {
    encode_record(record).map_err(|_| {
        unavailable(
            "db::gh_speech::encoded",
            "record_encoding",
            serde_json::json!({"incarnation": record.incarnation}),
        )
    })
}

/// The form in which a record is saved. A list of commands that came with AFT
/// is most of a record's size and the same for every command, so it is stored
/// once and the record keeps its digest beside empty bytes. An older AFT
/// decodes such a record, finds that the empty bytes don't match the digest,
/// and refuses its writes.
///
/// Call it in the transaction that saves the record, so that no other one can
/// remove the list in between.
fn encoded_for_row(
    tx: &Transaction<'_>,
    record: &AuthorityRecord,
) -> Result<(String, Vec<u8>), Refusal> {
    let shared = match &record.policy {
        Some(policy) if policy.is_built_in() && policy_bytes_valid(policy) => {
            rows::store_command_list(
                tx,
                &policy.digest,
                &policy.signed_envelope,
                crate::db::call_ledger::now_ms(),
            )
            .map_err(db_error)?
        }
        _ => false,
    };
    if !shared {
        return encoded(record);
    }
    let mut short = record.clone();
    if let Some(policy) = &mut short.policy {
        policy.signed_envelope.clear();
    }
    encoded(&short)
}

/// Put the list that a record names by its digest back into the record. The
/// digest is part of the record and covered by the record's own digest.
fn read_command_list(
    conn: &rusqlite::Connection,
    record: &mut AuthorityRecord,
) -> Result<(), Refusal> {
    let invalid = |check| {
        unavailable(
            "db::gh_speech::load",
            check,
            serde_json::json!({"incarnation": record.incarnation}),
        )
    };
    let Some(policy) = &mut record.policy else {
        return Ok(());
    };
    if !policy.is_built_in() || !policy.signed_envelope.is_empty() {
        return Ok(());
    }
    policy.signed_envelope = rows::command_list(conn, &policy.digest)
        .map_err(db_error)?
        .ok_or_else(|| invalid("command_list_missing"))?;
    if !policy_bytes_valid(policy) {
        return Err(invalid("command_list_digest_mismatch"));
    }
    Ok(())
}

/// Every use of a saved authority comes through here. The last check before a
/// send does so inside its write transaction, so it reads the stored command
/// list then, not earlier.
fn load(conn: &rusqlite::Connection, incarnation: &str) -> Result<StoredAuthority, Refusal> {
    let invalid = |check| {
        unavailable(
            "db::gh_speech::load",
            check,
            serde_json::json!({"incarnation": incarnation}),
        )
    };
    let row = rows::load(conn, incarnation).map_err(db_error)?;
    let Some(AuthorityRow {
        record_json: text,
        record_digest: digest,
        ticket_digest,
        phase,
        generation,
        minting_run,
        harness,
        session_id: session,
        task_id: task,
    }) = row
    else {
        return Err(invalid("authority_row_missing"));
    };
    if digest.as_slice() != blake3::hash(text.as_bytes()).as_bytes() {
        return Err(invalid("record_digest_mismatch"));
    }
    let mut record: AuthorityRecord =
        serde_json::from_str(&text).map_err(|_| invalid("record_decode"))?;
    record.launch.validate()?;
    if record.incarnation != incarnation
        || record.minting_run != minting_run
        || record.harness != harness
        || record.session_id != session
        || record.task_id != task
    {
        return Err(invalid(if record.incarnation != incarnation {
            "incarnation_mismatch"
        } else if record.minting_run != minting_run {
            "minting_run_mismatch"
        } else if record.harness != harness {
            "harness_mismatch"
        } else if record.session_id != session {
            "session_mismatch"
        } else {
            "task_mismatch"
        }));
    }
    read_command_list(conn, &mut record)?;
    Ok(StoredAuthority {
        record,
        ticket_digest,
        phase,
        generation,
    })
}

/// The stored record of a row about to be revoked, re-encoded without its start
/// policy. The policy names a list of commands, or holds a full copy of it in
/// records of older AFT versions, and only the send gate of a live row reads
/// it. A revoked row is refused before any policy check. Every field a refused lookup still
/// verifies (identity columns, launch scopes, seal) is kept.
///
/// `None` leaves the record as it is: the row is absent or already revoked, or
/// its record has no policy or does not verify. Revocation must still succeed
/// for a row this cannot read.
fn without_start_policy(
    conn: &rusqlite::Connection,
    incarnation: &str,
) -> rusqlite::Result<Option<(String, Vec<u8>)>> {
    let row: Option<(String, Vec<u8>)> = conn
        .query_row(
            "SELECT record_json,record_digest FROM gh_speech_authorities WHERE incarnation=?1 AND phase!='revoked'",
            [incarnation],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    let Some((text, digest)) = row else {
        return Ok(None);
    };
    if digest.as_slice() != blake3::hash(text.as_bytes()).as_bytes() {
        return Ok(None);
    }
    let Ok(mut record) = serde_json::from_str::<AuthorityRecord>(&text) else {
        return Ok(None);
    };
    if record.policy.take().is_none() {
        return Ok(None);
    }
    Ok(encode_record(&record).ok())
}

fn check_not_revoked(conn: &rusqlite::Connection, incarnation: &str) -> Result<(), Refusal> {
    let revoked: bool = conn
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM gh_speech_task_revocations WHERE incarnation=?1)",
            [incarnation],
            |row| row.get(0),
        )
        .map_err(db_error)?;
    if revoked {
        return Err(Refusal::new(Code::AuthorityUnavailable, "revoked"));
    }
    Ok(())
}

fn check_scopes(conn: &rusqlite::Connection, launch: &LaunchAuthority) -> Result<(), Refusal> {
    for (role, scope) in launch.required_scopes() {
        let key = ScopeKey::from_stamp(scope);
        let ended: bool = conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM gh_speech_scope_ends WHERE owner=?1 AND scope_ref=?2 AND epoch=?3)",
            params![key.owner,key.scope_ref,key.epoch.to_string()], |row| row.get(0),
        ).map_err(db_error)?;
        if ended {
            return Err(Refusal::scoped(Code::ScopeEnded, "ended_previously", role));
        }
    }
    Ok(())
}

impl Store {
    #[doc(hidden)]
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self {
            path: path.into(),
            anchor: Arc::default(),
        }
    }

    pub(crate) fn path(&self) -> &Path {
        &self.path
    }

    pub(crate) fn connect(&self) -> Result<TrackedConnection, Refusal> {
        self.connect_with(|| rows::connect(&self.path))
    }

    fn immediate_write<T>(
        &self,
        mut write: impl FnMut(&Transaction<'_>) -> Result<T, Refusal>,
    ) -> Result<T, Refusal> {
        let mut attempt = |mut conn: StepConnection<'_>, deadline: Instant| {
            conn.busy_timeout(deadline.saturating_duration_since(Instant::now()))
                .map_err(db_error)?;
            let tx = conn
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(db_error)?;
            let result = write(&tx)?;
            tx.commit().map_err(db_error)?;
            Ok(result)
        };
        let deadline = Instant::now() + crate::db::TOOL_RETRY_BUSY_WAIT;
        loop {
            let result = self
                .step(deadline.saturating_duration_since(Instant::now()))
                .and_then(|conn| attempt(conn, deadline));
            let Err(error) = result else { return result };
            let remaining = deadline.saturating_duration_since(Instant::now());
            if error.reason != "storage_busy" || remaining.is_zero() {
                return Err(error);
            }
            // SQLite can report a lock without calling its busy handler.
            // Back off before retrying the rolled-back transaction.
            std::thread::sleep(remaining.min(Duration::from_millis(5)));
            if Instant::now() >= deadline {
                return Err(error);
            }
        }
    }

    fn connect_with(
        &self,
        open: impl Fn() -> rusqlite::Result<TrackedConnection>,
    ) -> Result<TrackedConnection, Refusal> {
        self.try_connect_with(open)
            .map_err(StorageError::logged_refusal)
    }

    fn try_connect_with(
        &self,
        open: impl Fn() -> rusqlite::Result<TrackedConnection>,
    ) -> Result<TrackedConnection, StorageError> {
        let open = || Self::checked_connection(open()?);
        self.keep_anchor(open)?;
        open()
    }

    /// A connection for one short step that reads, or commits one transaction,
    /// without calling back into other code. See [`Self::try_step`].
    fn step(&self, busy_timeout: Duration) -> Result<StepConnection<'_>, Refusal> {
        self.try_step(busy_timeout)
            .map_err(StorageError::logged_refusal)
    }

    /// Reuses the shared idle connection if nothing else uses it right now,
    /// which saves opening the database and reading its schema. A step never
    /// waits for another one here: it opens its own connection instead.
    fn try_step(&self, busy_timeout: Duration) -> Result<StepConnection<'_>, StorageError> {
        let open =
            || Self::checked_connection(rows::connect_with_busy_timeout(&self.path, busy_timeout)?);
        self.keep_anchor(open)?;
        let Some(conn) = self.idle_anchor() else {
            return open().map(StepConnection::Own);
        };
        conn.busy_timeout(busy_timeout)?;
        Self::check_connection(&conn)?;
        Ok(StepConnection::Shared(conn))
    }

    fn idle_anchor(&self) -> Option<DbGuard<'_>> {
        let anchor = self.anchor.get()?;
        // After the database file was replaced, the anchor still has the old
        // one open. Only a new connection sees the current file.
        if anchor.identity.is_none() || file_identity::identity_of(&self.path) != anchor.identity {
            return None;
        }
        let conn = anchor.connection.try_lock().ok()?;
        // Never continue a transaction that an earlier step couldn't end.
        conn.is_autocommit().then_some(conn)
    }

    pub(crate) fn keep_schema_connection(&self, conn: TrackedConnection) {
        conn.close_in_background();
        // Steps commit on this connection. Without durable commits it isn't
        // kept, and the first step opens one that has them.
        if let Err(error) = rows::make_durable(&conn) {
            crate::slog_warn!("speech store could not keep its schema connection: {error}");
            return;
        }
        let Ok(()) = self.keep_anchor(|| Ok::<_, std::convert::Infallible>(conn));
    }

    fn keep_anchor<E>(&self, open: impl FnOnce() -> Result<TrackedConnection, E>) -> Result<(), E> {
        if self.anchor.get().is_some() {
            return Ok(());
        }

        // An idle connection keeps the database open while SQLite handles are
        // closed in the background. Only SQLite's last close takes the exclusive
        // lock for WAL cleanup. Queue the anchor's close behind request handles.
        let _filesystem = file_identity::filesystem_guard();
        let mut anchors = ANCHORS
            .get_or_init(Default::default)
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if self.anchor.get().is_some() {
            return Ok(());
        }
        let key = file_identity::identity_of(&self.path).map_or_else(
            || {
                AnchorKey::Path(
                    self.path
                        .canonicalize()
                        .unwrap_or_else(|_| self.path.clone()),
                )
            },
            AnchorKey::File,
        );
        anchors.retain(|_, anchor| anchor.strong_count() != 0);
        let anchor = if let Some(anchor) = anchors.get(&key).and_then(Weak::upgrade) {
            anchor
        } else {
            let anchor = Arc::new(Anchor {
                identity: match &key {
                    AnchorKey::File(identity) => Some(*identity),
                    AnchorKey::Path(_) => None,
                },
                connection: DbMutex::new(open()?),
            });
            anchors.insert(key, Arc::downgrade(&anchor));
            anchor
        };
        self.anchor.get_or_init(|| anchor);
        Ok(())
    }

    fn checked_connection(conn: TrackedConnection) -> Result<TrackedConnection, StorageError> {
        Self::check_connection(&conn)?;
        Ok(conn)
    }

    fn check_connection(conn: &TrackedConnection) -> Result<(), StorageError> {
        let mode: String = conn.pragma_query_value(None, "journal_mode", |row| row.get(0))?;
        if mode != "wal" {
            return Err(StorageError::JournalNotWal);
        }
        let schema = rows::schema_version(conn)?;
        if schema < 22 {
            return Err(StorageError::SchemaTooOld(schema));
        }
        Ok(())
    }

    pub(crate) fn capture(&self, record: &AuthorityRecord) -> Result<(), Refusal> {
        record.launch.validate()?;
        if record.incarnation.is_empty()
            || record.minting_run.is_empty()
            || record.task_id.is_empty()
            || record.session_id.is_empty()
            || record.seal.is_some()
        {
            return Err(unavailable(
                "db::gh_speech::capture",
                if record.incarnation.is_empty() {
                    "incarnation_empty"
                } else if record.minting_run.is_empty() {
                    "minting_run_empty"
                } else if record.task_id.is_empty() {
                    "task_empty"
                } else if record.session_id.is_empty() {
                    "session_empty"
                } else {
                    "already_sealed"
                },
                serde_json::json!({"incarnation": record.incarnation, "session_id": record.session_id, "task_id": record.task_id}),
            ));
        }
        let mut row = AuthorityRow {
            record_json: String::new(),
            record_digest: Vec::new(),
            ticket_digest: None,
            phase: "candidate".into(),
            generation: 0,
            minting_run: record.minting_run.clone(),
            harness: record.harness.clone(),
            session_id: record.session_id.clone(),
            task_id: record.task_id.clone(),
        };
        self.immediate_write(|tx| {
            check_scopes(tx, &record.launch)?;
            check_not_revoked(tx, &record.incarnation)?;
            (row.record_json, row.record_digest) = encoded_for_row(tx, record)?;
            rows::capture(tx, &record.incarnation, &row).map_err(db_error)
        })
    }

    pub(crate) fn seal(&self, incarnation: &str, seal: &ExecutionSeal) -> Result<(), Refusal> {
        if seal.child_pid == 0 || seal.child_start_time_ms == 0 || seal.birth_identity.is_empty() {
            return Err(Refusal::new(
                Code::AuthorityUnavailable,
                "task_unverifiable",
            ));
        }
        let mut conn = self.step(crate::db::TOOL_RETRY_BUSY_WAIT)?;
        // Reading the committed revocation does not need the write lock. Recheck
        // inside the transaction in case a revocation committed while we waited.
        check_not_revoked(&conn, incarnation)?;
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(db_error)?;
        check_not_revoked(&tx, incarnation)?;
        let mut stored = load(&tx, incarnation)?;
        check_scopes(&tx, &stored.record.launch)?;
        if stored.phase != "candidate" || stored.record.seal.as_ref().is_some_and(|old| old != seal)
        {
            return Err(unavailable(
                "db::gh_speech::seal",
                if stored.phase != "candidate" {
                    "not_candidate"
                } else {
                    "seal_mismatch"
                },
                serde_json::json!({"incarnation": incarnation, "generation": stored.generation}),
            ));
        }
        stored.record.seal = Some(seal.clone());
        let (text, digest) = encoded_for_row(&tx, &stored.record)?;
        tx.execute("UPDATE gh_speech_authorities SET record_json=?2,record_digest=?3,generation=generation+1 WHERE incarnation=?1",
            params![incarnation,text,digest]).map_err(db_error)?;
        tx.commit().map_err(db_error)
    }

    pub(crate) fn activate(
        &self,
        incarnation: &str,
        digest: &[u8; 32],
        minting_run: &str,
    ) -> Result<(), Refusal> {
        let mut conn = self.step(rows::BUSY_TIMEOUT)?;
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(db_error)?;
        check_not_revoked(&tx, incarnation)?;
        let stored = load(&tx, incarnation)?;
        check_scopes(&tx, &stored.record.launch)?;
        if stored.record.minting_run != minting_run
            || stored.phase != "candidate"
            || stored.record.seal.is_none()
        {
            return Err(unavailable(
                "db::gh_speech::activate",
                if stored.record.minting_run != minting_run {
                    "minting_run_mismatch"
                } else if stored.phase != "candidate" {
                    "not_candidate"
                } else {
                    "seal_missing"
                },
                serde_json::json!({"incarnation": incarnation, "generation": stored.generation}),
            ));
        }
        if let Some(reason) = &stored.record.ineligible_reason {
            return Err(Refusal::new(Code::AuthorityUnavailable, reason));
        }
        if stored.record.policy.is_none() || stored.record.bindings.is_empty() {
            return Err(Refusal::new(
                Code::AuthorityUnavailable,
                "start_policy_missing",
            ));
        }
        tx.execute("UPDATE gh_speech_authorities SET phase='active',ticket_digest=?2,generation=generation+1 WHERE incarnation=?1",
            params![incarnation,digest.as_slice()]).map_err(db_error)?;
        tx.commit().map_err(db_error)
    }
}

impl Store {
    /// A digest hit identifies issued state only. Authorizing it still requires
    /// loading the saved authority and checking revocation, scopes and execution.
    pub(crate) fn recognizes_ticket_digest(&self, digest: &[u8]) -> Result<bool, Refusal> {
        self.step(rows::BUSY_TIMEOUT)?
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM gh_speech_authorities WHERE ticket_digest=?1)",
                [digest],
                |row| row.get(0),
            )
            .map_err(db_error)
    }

    pub(crate) fn get(&self, incarnation: &str) -> Result<StoredAuthority, Refusal> {
        let conn = self.step(rows::BUSY_TIMEOUT)?;
        let value = load(&conn, incarnation)?;
        check_scopes(&conn, &value.record.launch)?;
        check_not_revoked(&conn, incarnation)?;
        Ok(value)
    }

    /// The caller holds admission through this read and the final send gate.
    /// Only sealing and activation may advance a foreground authority while its
    /// provider preflight is in flight; neither may change its launch authority.
    pub(crate) fn revalidate_authority(
        &self,
        previous: &StoredAuthority,
        ticket_digest: &[u8; 32],
        foreground: bool,
    ) -> Result<StoredAuthority, Refusal> {
        let current = self.get(&previous.record.incarnation)?;
        let invalid = |check| {
            unavailable(
                "db::gh_speech::revalidate_authority",
                check,
                serde_json::json!({"incarnation": previous.record.incarnation, "generation": current.generation, "expected_generation": previous.generation}),
            )
        };
        let mut immutable = current.record.clone();
        immutable.seal = previous.record.seal.clone();
        if immutable != previous.record {
            return Err(invalid("authority_fields_changed"));
        }
        let sealed = previous.record.seal.is_none() && current.record.seal.is_some();
        if previous.record.seal != current.record.seal
            && !(foreground
                && previous.phase == "candidate"
                && sealed
                && current.record.seal.as_ref().is_some_and(|seal| {
                    seal.child_pid != 0
                        && seal.child_start_time_ms != 0
                        && !seal.birth_identity.is_empty()
                }))
        {
            return Err(invalid("seal_changed"));
        }
        let activated = foreground
            && previous.phase == "candidate"
            && current.phase == "active"
            && previous.ticket_digest.is_none()
            && current.ticket_digest.as_deref() == Some(ticket_digest.as_slice());
        if (current.phase != previous.phase || current.ticket_digest != previous.ticket_digest)
            && !activated
        {
            return Err(invalid("activation_changed"));
        }
        if (activated && current.record.seal.is_none())
            || previous
                .generation
                .checked_add(i64::from(sealed) + i64::from(activated))
                != Some(current.generation)
        {
            return Err(invalid("unclassified_generation_change"));
        }
        Ok(current)
    }

    pub(crate) fn find_digest(
        &self,
        digest: &[u8; 32],
        current_run: &str,
    ) -> Result<StoredAuthority, Refusal> {
        let conn = self.step(rows::BUSY_TIMEOUT)?;
        let incarnation: Option<String> = conn
            .query_row(
                "SELECT incarnation FROM gh_speech_authorities WHERE ticket_digest=?1",
                [digest.as_slice()],
                |row| row.get(0),
            )
            .optional()
            .map_err(db_error)?;
        let stored = load(
            &conn,
            &incarnation.ok_or_else(|| {
                unavailable(
                    "db::gh_speech::find_digest",
                    "ticket_row_missing",
                    serde_json::json!({}),
                )
            })?,
        )?;
        check_scopes(&conn, &stored.record.launch)?;
        check_not_revoked(&conn, &stored.record.incarnation)?;
        if stored.record.minting_run == current_run
            || stored.phase != "active"
            || stored.ticket_digest.as_deref() != Some(digest.as_slice())
            || stored.record.seal.is_none()
            || stored.record.ineligible_reason.is_some()
        {
            return Err(unavailable(
                "db::gh_speech::find_digest",
                if stored.record.minting_run == current_run {
                    "same_minting_run"
                } else if stored.phase != "active" {
                    "not_active"
                } else if stored.ticket_digest.as_deref() != Some(digest.as_slice()) {
                    "ticket_digest_mismatch"
                } else if stored.record.seal.is_none() {
                    "seal_missing"
                } else {
                    "ineligible"
                },
                serde_json::json!({"incarnation": stored.record.incarnation, "generation": stored.generation}),
            ));
        }
        Ok(stored)
    }

    pub(crate) fn incarnation_for_task(
        &self,
        session: &str,
        task: &str,
    ) -> Result<Vec<String>, Refusal> {
        let conn = self.step(rows::BUSY_TIMEOUT)?;
        let mut stmt = conn
            .prepare(
                "SELECT incarnation FROM gh_speech_authorities WHERE session_id=?1 AND task_id=?2",
            )
            .map_err(db_error)?;
        let rows = stmt
            .query_map(params![session, task], |row| row.get(0))
            .map_err(db_error)?;
        rows.collect::<rusqlite::Result<Vec<_>>>().map_err(db_error)
    }

    pub(crate) fn revoke(&self, incarnation: &str, reason: &str) -> Result<(), Refusal> {
        self.write_revocation(incarnation, reason)
            .map_err(StorageError::logged_refusal)
    }

    pub(super) fn write_revocation(
        &self,
        incarnation: &str,
        reason: &str,
    ) -> Result<(), StorageError> {
        let mut conn = self.try_step(rows::BUSY_TIMEOUT)?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute("INSERT OR IGNORE INTO gh_speech_task_revocations(incarnation,reason,recorded_at_ms) VALUES(?1,?2,?3)",
            params![incarnation,reason,crate::db::call_ledger::now_ms()])?;
        match without_start_policy(&tx, incarnation)? {
            Some((text, digest)) => tx.execute("UPDATE gh_speech_authorities SET phase='revoked',record_json=?2,record_digest=?3,generation=generation+1 WHERE incarnation=?1 AND phase!='revoked'",
                params![incarnation,text,digest])?,
            None => tx.execute("UPDATE gh_speech_authorities SET phase='revoked',generation=generation+1 WHERE incarnation=?1 AND phase!='revoked'",
                [incarnation])?,
        };
        Ok(tx.commit()?)
    }

    pub(crate) fn record_end(&self, proof: &ValidatedEnd) -> Result<(), Refusal> {
        Self::record_end_on(&mut *self.step(rows::BUSY_TIMEOUT)?, proof)
    }

    pub(super) fn record_end_with_budget(
        &self,
        proof: &ValidatedEnd,
        remaining: std::time::Duration,
    ) -> Result<(), Refusal> {
        let mut connection = self.step(remaining)?;
        Self::record_end_on(&mut connection, proof)
    }

    fn record_end_on(conn: &mut rusqlite::Connection, proof: &ValidatedEnd) -> Result<(), Refusal> {
        let key = proof.key();
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(db_error)?;
        rows::record_end(
            &tx,
            &ScopeEndRow {
                owner: key.owner.clone(),
                scope_ref: key.scope_ref.clone(),
                epoch: key.epoch.to_string(),
                evidence_json: proof.evidence().to_string(),
                recorded_at_ms: crate::db::call_ledger::now_ms(),
            },
        )
        .map_err(db_error)?;
        tx.commit().map_err(db_error)
    }

    pub(crate) fn check_launch(&self, launch: &LaunchAuthority) -> Result<(), Refusal> {
        launch.validate()?;
        let conn = self.step(rows::BUSY_TIMEOUT)?;
        check_scopes(&conn, launch)
    }

    /// Persist a stable nonce and fingerprint before acquiring the final send gate.
    pub(crate) fn prepare_request(
        &self,
        nonce: &str,
        incarnation: &str,
        payload_digest: &[u8; 32],
        expect_json: &str,
    ) -> Result<(), Refusal> {
        if nonce.is_empty() || nonce.len() > 256 || incarnation.is_empty() {
            return Err(unavailable(
                "db::gh_speech::prepare_request",
                if nonce.is_empty() {
                    "nonce_empty"
                } else if nonce.len() > 256 {
                    "nonce_too_long"
                } else {
                    "incarnation_empty"
                },
                serde_json::json!({"incarnation": incarnation, "nonce_bytes": nonce.len()}),
            ));
        }
        let mut conn = self.step(rows::BUSY_TIMEOUT)?;
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(db_error)?;
        let existing: Option<(String,Vec<u8>,String)> = tx.query_row(
            "SELECT incarnation,payload_digest,expect_json FROM gh_speech_requests WHERE request_nonce=?1",
            [nonce],|row|Ok((row.get(0)?,row.get(1)?,row.get(2)?)),
        ).optional().map_err(db_error)?;
        match existing {
            Some((owner, digest, expect))
                if owner == incarnation && digest == payload_digest && expect == expect_json => {}
            Some((owner, digest, _)) => {
                return Err(unavailable(
                    "db::gh_speech::prepare_request",
                    if owner != incarnation {
                        "nonce_owner_mismatch"
                    } else if digest != payload_digest {
                        "nonce_payload_mismatch"
                    } else {
                        "nonce_expect_mismatch"
                    },
                    serde_json::json!({"incarnation": incarnation}),
                ))
            }
            None => {
                tx.execute("INSERT INTO gh_speech_requests(request_nonce,incarnation,payload_digest,expect_json,prepared_at_ms) VALUES(?1,?2,?3,?4,?5)",
                    params![nonce,incarnation,payload_digest.as_slice(),expect_json,crate::db::call_ledger::now_ms()]).map_err(db_error)?;
            }
        }
        tx.commit().map_err(db_error)
    }

    /// The callback must be synchronous: production passes a pre-reserved send-queue
    /// slot, so this callback only enqueues the send and never waits for a response.
    pub(crate) fn final_gate<T>(
        &self,
        incarnation: &str,
        nonce: &str,
        expected_generation: i64,
        current_policy: &PolicySnapshot,
        send: impl FnOnce() -> Result<T, Refusal>,
    ) -> Result<T, GateError> {
        self.final_gate_kind(
            incarnation,
            nonce,
            expected_generation,
            current_policy,
            false,
            send,
        )
    }

    pub(crate) fn final_foreground_gate<T>(
        &self,
        incarnation: &str,
        nonce: &str,
        expected_generation: i64,
        current_policy: &PolicySnapshot,
        send: impl FnOnce() -> Result<T, Refusal>,
    ) -> Result<T, GateError> {
        self.final_gate_kind(
            incarnation,
            nonce,
            expected_generation,
            current_policy,
            true,
            send,
        )
    }

    fn final_gate_kind<T>(
        &self,
        incarnation: &str,
        nonce: &str,
        expected_generation: i64,
        current_policy: &PolicySnapshot,
        allow_candidate: bool,
        send: impl FnOnce() -> Result<T, Refusal>,
    ) -> Result<T, GateError> {
        let mut conn = self.connect().map_err(GateError::BeforeSend)?;
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(db_error)
            .map_err(GateError::BeforeSend)?;
        validate_gate(
            &tx,
            incarnation,
            nonce,
            expected_generation,
            current_policy,
            allow_candidate,
        )
        .map_err(GateError::BeforeSend)?;
        let result = send().map_err(GateError::BeforeSend)?;
        tx.commit().map_err(|error| {
            log::warn!("speech gate commit failed after enqueue: {error}");
            GateError::AfterSend
        })?;
        Ok(result)
    }
}

fn validate_gate(
    conn: &rusqlite::Connection,
    incarnation: &str,
    nonce: &str,
    expected_generation: i64,
    current_policy: &PolicySnapshot,
    allow_candidate: bool,
) -> Result<(), Refusal> {
    let stored = load(conn, incarnation)?;
    check_scopes(conn, &stored.record.launch)?;
    check_not_revoked(conn, incarnation)?;
    if (stored.phase != "active" && !(allow_candidate && stored.phase == "candidate"))
        || stored.generation != expected_generation
    {
        return Err(unavailable(
            "db::gh_speech::validate_gate",
            if stored.phase != "active" && !(allow_candidate && stored.phase == "candidate") {
                "phase_mismatch"
            } else {
                "authority_generation_mismatch"
            },
            serde_json::json!({"incarnation": incarnation, "generation": stored.generation, "expected_generation": expected_generation, "allow_candidate": allow_candidate}),
        ));
    }
    let prepared: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM gh_speech_requests WHERE request_nonce=?1 AND incarnation=?2)",
        params![nonce,incarnation], |row| row.get(0),
    ).map_err(db_error)?;
    if !prepared {
        return Err(unavailable(
            "db::gh_speech::validate_gate",
            "request_not_prepared",
            serde_json::json!({"incarnation": incarnation}),
        ));
    }
    let start = stored.record.policy.as_ref().ok_or_else(|| {
        unavailable(
            "db::gh_speech::validate_gate",
            "start_policy_missing",
            serde_json::json!({"incarnation": incarnation}),
        )
    })?;
    // The caller compared the commands of both lists. The record that holds the
    // first one was checked by its own digest when it was loaded.
    if current_policy.is_built_in_now() && start.is_built_in() && policy_bytes_valid(start) {
        Ok(())
    } else {
        Err(Refusal::new(Code::PolicyDenied, "manifest_rollback"))
    }
}

fn policy_bytes_valid(policy: &PolicySnapshot) -> bool {
    use sha2::Digest;
    !policy.artifact_id.is_empty()
        && policy.version > 0
        && !policy.signed_envelope.is_empty()
        && policy.digest.as_slice() == sha2::Sha256::digest(&policy.signed_envelope).as_slice()
}

#[cfg(test)]
mod tests;

impl Store {
    #[doc(hidden)]
    pub fn scope_ended(&self, scope: &subc_protocol::scope::ScopeStamp) -> Result<bool, Refusal> {
        let conn = self.step(rows::BUSY_TIMEOUT)?;
        let key = ScopeKey::from_stamp(scope);
        conn.query_row("SELECT EXISTS(SELECT 1 FROM gh_speech_scope_ends WHERE owner=?1 AND scope_ref=?2 AND epoch=?3)",params![key.owner,key.scope_ref,key.epoch.to_string()],|row|row.get(0)).map_err(db_error)
    }
}
