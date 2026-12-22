//! Storage identity for undo and named checkpoints. The route's native identity
//! remains unchanged for tool arguments, grants, replies and task ownership.

use std::borrow::Cow;
use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use aft_base::prefrontal::is_principal;
use rusqlite::Connection;
use serde::{Deserialize, Serialize};
use subc_protocol::scope::{ScopeKind, ScopeStamp};
use subc_protocol::Principal;

use crate::db::{state, DbMutex};
use crate::harness::Harness;

#[cfg(test)]
mod tests;

pub const AGENT_SEGMENT: &str = "agent";
pub const STALE_WRITER: &str =
    "This chat moved to another harness; undo history now lives with the current session.";
pub const HISTORY_UNAVAILABLE: &str = "Undo history is unavailable; try again.";

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct Namespace {
    pub segment: String,
    pub session: String,
}

#[derive(Clone, Debug)]
pub struct HeadRoute<'a> {
    pub native: Namespace,
    pub agent: &'a str,
    pub owner: String,
    pub scope_ref: &'a str,
    pub epoch: u64,
}

/// The agent of a managed head chat, whose undo history is that agent's, and
/// the chat's own namespace. `None` for every other chat: it keeps its native
/// history.
pub fn managed_head<'a>(
    harness: &str,
    session: &str,
    stamp: &'a ScopeStamp,
) -> Option<(Namespace, &'a str)> {
    if stamp.kind != ScopeKind::Head {
        return None;
    }
    head_agent(harness, session, stamp, &stamp.owner)
}

/// [`managed_head`] for a background task, from the stamp in its record. A
/// command that a head's program waited for is recorded under the program's run
/// scope. Admission had matched the run's agent to that head, so the command's
/// files belong to the head's history too.
pub fn managed_head_of_task<'a>(
    harness: &str,
    session: &str,
    stamp: &'a ScopeStamp,
) -> Option<(Namespace, &'a str)> {
    let agent_run = stamp.kind == ScopeKind::Ephemeral
        && present(&stamp.attributes.run_id).is_some()
        && present(&stamp.attributes.on_behalf_of_agent).is_none();
    if !agent_run {
        return managed_head(harness, session, stamp);
    }
    head_agent(harness, session, stamp, &stamp.parent.as_ref()?.owner)
}

fn head_agent<'a>(
    harness: &str,
    session: &str,
    stamp: &'a ScopeStamp,
    head_owner: &Principal,
) -> Option<(Namespace, &'a str)> {
    let harness = harness.parse::<Harness>().ok()?;
    if !stamp.owner_authorized
        || !is_principal(head_owner)
        || matches!(harness, Harness::Mcp { .. })
        || !Namespace::is_bound_session(session)
    {
        return None;
    }
    let agent = present(&stamp.attributes.agent_id)?;
    Some((Namespace::native(&harness, session), agent))
}

fn present(value: &Option<String>) -> Option<&str> {
    value.as_deref().filter(|value| !value.is_empty())
}

/// The history of a chat known to be `agent`'s. `None` when its native session
/// is bound to another agent; a session not bound yet is no obstacle.
pub(crate) fn attested(bound: Option<&str>, agent: &str) -> Option<Namespace> {
    bound
        .is_none_or(|bound| bound == agent)
        .then(|| Namespace::agent(agent))
}

#[derive(Debug)]
pub enum EnterError {
    Stale,
    Unavailable(String),
}

pub struct AgentHistory {
    _guard: crate::fs_lock::AdvisoryLockGuard,
    namespace: Namespace,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Access {
    Write,
    Purge,
}

#[derive(Serialize, Deserialize)]
struct Binding {
    owner: String,
    scope_ref: String,
    epoch: u64,
    native: Namespace,
}

impl Binding {
    fn same_scope(&self, route: &HeadRoute<'_>) -> bool {
        self.owner == route.owner && self.scope_ref == route.scope_ref
    }

    fn matches(&self, route: &HeadRoute<'_>) -> bool {
        self.same_scope(route) && self.epoch == route.epoch && self.native == route.native
    }
}

fn is_stale(binding: Option<&Binding>, seen_epoch: Option<u64>, route: &HeadRoute<'_>) -> bool {
    // A local switch keeps the scope ref and raises the epoch; until then,
    // admitted writes join the same history. A new ref means a transfer to another disk.
    if let Some(active) = binding.filter(|active| active.same_scope(route)) {
        return route.epoch < active.epoch
            || (route.epoch == active.epoch && route.native != active.native);
    }
    seen_epoch.is_some_and(|seen| route.epoch <= seen)
}

impl AgentHistory {
    fn admit_under_lease(db: &DbMutex, route: &HeadRoute<'_>) -> Result<bool, EnterError> {
        let conn = db
            .lock()
            .map_err(|error| EnterError::Unavailable(string(error)))?;
        let current = binding(&conn, route.agent).map_err(EnterError::Unavailable)?;
        let alias = bound_agent(&conn, &route.native).map_err(EnterError::Unavailable)?;
        if current.as_ref().is_some_and(|active| active.matches(route)) {
            return exact_binding_admitted(alias.as_deref(), route);
        }
        let seen = seen_epoch(&conn, &scope_key(route)).map_err(EnterError::Unavailable)?;
        if is_stale(current.as_ref(), seen, route) {
            return Err(EnterError::Stale);
        }
        if alias.as_deref() != Some(route.agent)
            || !current
                .as_ref()
                .is_some_and(|active| active.same_scope(route) && active.native == route.native)
        {
            return Ok(false);
        }
        // The writer is unchanged. The transaction serializes concurrent epoch
        // bumps without waiting for already admitted edits to finish.
        durable_transaction(&conn, |tx| {
            let Some(active) = binding(tx, route.agent)?
                .filter(|active| active.same_scope(route) && active.native == route.native)
            else {
                return Ok(Ok(false));
            };
            if bound_agent(tx, &route.native)?.as_deref() != Some(route.agent) {
                return Ok(Ok(false));
            }
            if active.epoch > route.epoch {
                return Ok(Err(EnterError::Stale));
            }
            if route.epoch > active.epoch {
                write_binding(tx, route)?;
            }
            Ok(Ok(true))
        })
        .map_err(EnterError::Unavailable)?
    }

    fn register_until(
        root: &Path,
        db: &DbMutex,
        route: &HeadRoute<'_>,
        deadline: Instant,
    ) -> Result<(), EnterError> {
        // The caller has drained admitted writes under the exclusive lease.
        // Pin alias resolution against copy and portable history operations.
        let _native =
            lock_native(root, &route.native, deadline).map_err(EnterError::Unavailable)?;
        let scope = scope_key(route);
        let conn = db
            .lock()
            .map_err(|error| EnterError::Unavailable(string(error)))?;
        let current = binding(&conn, route.agent).map_err(EnterError::Unavailable)?;
        let seen = seen_epoch(&conn, &scope).map_err(EnterError::Unavailable)?;
        if is_stale(current.as_ref(), seen, route) {
            return Err(EnterError::Stale);
        }
        let alias = bound_agent(&conn, &route.native).map_err(EnterError::Unavailable)?;
        if current.as_ref().is_some_and(|active| active.matches(route))
            && exact_binding_admitted(alias.as_deref(), route)?
        {
            return Ok(());
        }
        durable_transaction(&conn, |tx| {
            write_binding(tx, route)?;
            set_alias(tx, &route.native, route.agent)
        })
        .map_err(EnterError::Unavailable)
    }

    /// Keep the lease through the history operation, including post-edit
    /// annotations. Reads never register a route.
    pub fn enter(
        root: &Path,
        db: &DbMutex,
        route: &HeadRoute<'_>,
        access: Access,
    ) -> Result<Self, EnterError> {
        let deadline = request_deadline();
        let guard = open_agent_lock(root, route.agent).map_err(EnterError::Unavailable)?;
        wait_for_lock(&guard, access == Access::Purge, deadline)
            .map_err(EnterError::Unavailable)?;
        if Self::admit_under_lease(db, route)? {
            return Ok(Self::from_guard(route.agent, guard));
        }
        if access == Access::Purge {
            Self::register_until(root, db, route, deadline)?;
            return Ok(Self::from_guard(route.agent, guard));
        }
        guard
            .unlock()
            .map_err(|error| EnterError::Unavailable(string(error)))?;
        #[cfg(test)]
        tests::before_register();

        // Only one contender rechecks or drains the shared holders. Waiters
        // without the matching binding must not repeatedly take shared leases.
        let registrar = open_history_lock(
            root,
            &format!("register-{}", super::hash_session(route.agent)),
        )
        .map_err(EnterError::Unavailable)?;
        if !try_lock(&registrar, true).map_err(EnterError::Unavailable)? {
            #[cfg(test)]
            tests::waiting_for_registrar();
            wait_for_lock(&registrar, true, deadline).map_err(EnterError::Unavailable)?;
        }
        let _registrar = crate::fs_lock::AdvisoryLockGuard::from_locked_file(registrar);
        #[cfg(test)]
        tests::has_registrar();
        loop {
            wait_for_lock(&guard, false, deadline).map_err(EnterError::Unavailable)?;
            if Self::admit_under_lease(db, route)? {
                return Ok(Self::from_guard(route.agent, guard));
            }
            guard
                .unlock()
                .map_err(|error| EnterError::Unavailable(string(error)))?;
            wait_for_lock(&guard, true, deadline).map_err(EnterError::Unavailable)?;
            Self::register_until(root, db, route, deadline)?;
            guard
                .unlock()
                .map_err(|error| EnterError::Unavailable(string(error)))?;
        }
    }

    pub fn run<R>(&self, native: &Namespace, read_only: bool, run: impl FnOnce() -> R) -> R {
        with_selected_request(native, &self.namespace, read_only, run)
    }

    pub fn for_alias(root: &Path, agent: &str, exclusive: bool) -> Result<Self, String> {
        let guard = open_agent_lock(root, agent)?;
        wait_for_lock(&guard, exclusive, request_deadline())?;
        Ok(Self::from_guard(agent, guard))
    }

    /// Open the history of the head `agent` that started a background task in
    /// `native`. The task may outlive its chat's stay there, so this neither
    /// registers the route nor changes which session may write.
    pub fn for_task(
        root: &Path,
        db: &DbMutex,
        native: &Namespace,
        agent: &str,
    ) -> Result<Self, EnterError> {
        let deadline = request_deadline();
        let history = Self::for_alias(root, agent, false).map_err(EnterError::Unavailable)?;
        let conn = loop {
            match db.try_lock() {
                Ok(conn) => break conn,
                Err(std::sync::TryLockError::WouldBlock) => {
                    wait_to_retry(deadline).map_err(EnterError::Unavailable)?;
                }
                Err(error) => return Err(EnterError::Unavailable(string(error))),
            }
        };
        let bound = bound_agent(&conn, native).map_err(EnterError::Unavailable)?;
        drop(conn);
        attested(bound.as_deref(), agent).ok_or(EnterError::Stale)?;
        Ok(history)
    }

    fn from_guard(agent: &str, guard: std::fs::File) -> Self {
        Self {
            _guard: crate::fs_lock::AdvisoryLockGuard::from_locked_file(guard),
            namespace: Namespace::agent(agent),
        }
    }
}

fn exact_binding_admitted(alias: Option<&str>, route: &HeadRoute<'_>) -> Result<bool, EnterError> {
    match alias {
        Some(agent) if agent == route.agent => Ok(true),
        // Another agent registered this native session after this binding.
        Some(_) => Err(EnterError::Stale),
        None => Ok(false),
    }
}

// Copy and portable history pin the alias while they resolve native sessions.
pub(crate) fn lock_native(
    root: &Path,
    ns: &Namespace,
    deadline: Instant,
) -> Result<crate::fs_lock::LockGuard, String> {
    let dir = root.join(AGENT_SEGMENT).join(".history-locks");
    super::create_private_durable_dir(&dir).map_err(string)?;
    let key = super::hash_session(&format!("{}:{}", ns.segment, ns.session));
    crate::fs_lock::try_acquire(
        &dir.join(format!("native-{key}")),
        deadline.saturating_duration_since(Instant::now()),
    )
    .map_err(string)
}

pub(crate) fn request_deadline() -> Instant {
    super::locks::namespace_wait_deadline()
}

fn open_agent_lock(root: &Path, agent: &str) -> Result<std::fs::File, String> {
    open_history_lock(root, &super::hash_session(agent))
}

fn open_history_lock(root: &Path, name: &str) -> Result<std::fs::File, String> {
    let dir = root.join(AGENT_SEGMENT).join(".history-locks");
    super::create_private_durable_dir(&dir).map_err(string)?;
    let path = dir.join(name);
    crate::production_storage::refuse_write(&path).map_err(string)?;
    let mut options = crate::private_storage::options();
    options.read(true).write(true).create(true).truncate(false);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW);
    }
    options.open(&path).map_err(string)
}

fn try_lock(file: &std::fs::File, exclusive: bool) -> Result<bool, String> {
    match if exclusive {
        file.try_lock()
    } else {
        file.try_lock_shared()
    } {
        Ok(()) => Ok(true),
        Err(std::fs::TryLockError::WouldBlock) => Ok(false),
        Err(std::fs::TryLockError::Error(error)) => Err(string(error)),
    }
}

fn wait_for_lock(file: &std::fs::File, exclusive: bool, deadline: Instant) -> Result<(), String> {
    while !try_lock(file, exclusive)? {
        wait_to_retry(deadline)?;
    }
    Ok(())
}

fn wait_to_retry(deadline: Instant) -> Result<(), String> {
    let remaining = deadline.saturating_duration_since(Instant::now());
    if remaining.is_zero() {
        return Err("agent history lease stayed busy".into());
    }
    std::thread::sleep(remaining.min(Duration::from_millis(10)));
    if Instant::now() >= deadline {
        return Err("agent history lease stayed busy".into());
    }
    Ok(())
}

fn string(error: impl std::fmt::Display) -> String {
    error.to_string()
}

fn durable_transaction<T>(
    conn: &Connection,
    write: impl FnOnce(&Connection) -> Result<T, String>,
) -> Result<T, String> {
    let previous: i64 = conn
        .pragma_query_value(None, "synchronous", |row| row.get(0))
        .map_err(string)?;
    // WAL with synchronous=NORMAL can lose a returned commit on power loss.
    conn.pragma_update(None, "synchronous", "FULL")
        .map_err(string)?;
    let written = (|| {
        let tx =
            rusqlite::Transaction::new_unchecked(conn, rusqlite::TransactionBehavior::Immediate)
                .map_err(string)?;
        let value = write(&tx)?;
        #[cfg(test)]
        tests::before_commit();
        tx.commit().map_err(string)?;
        Ok(value)
    })();
    if let Err(error) = conn.pragma_update(None, "synchronous", previous) {
        crate::slog_warn!("could not restore aft.db synchronous pragma: {error}");
    }
    written
}

fn alias_key(native: &Namespace) -> String {
    format!("undo.alias.{}:{}", native.segment, native.session)
}

pub(crate) fn bound_agent(conn: &Connection, native: &Namespace) -> Result<Option<String>, String> {
    state::get_harness_state(conn, AGENT_SEGMENT, &alias_key(native)).map_err(string)
}

pub(super) fn agents_matching(
    conn: &Connection,
    harness: Option<&str>,
    session: Option<&str>,
) -> rusqlite::Result<std::collections::BTreeSet<String>> {
    let mut statement = conn.prepare(
        "SELECT key, value FROM harness_state WHERE harness = ?1 AND key GLOB 'undo.alias.*'",
    )?;
    let mut agents = std::collections::BTreeSet::new();
    for row in statement.query_map([AGENT_SEGMENT], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
    })? {
        let (key, agent) = row?;
        if let Some((segment, native)) = key["undo.alias.".len()..].split_once(':') {
            if harness.is_none_or(|h| h == segment) && session.is_none_or(|s| s == native) {
                agents.insert(agent);
            }
        }
    }
    Ok(agents)
}

fn set_alias(conn: &Connection, native: &Namespace, agent: &str) -> Result<(), String> {
    state::set_harness_state(conn, AGENT_SEGMENT, &alias_key(native), agent, now()).map_err(string)
}

fn binding_key(agent: &str) -> String {
    format!("undo.binding.{agent}")
}

fn write_binding(conn: &Connection, route: &HeadRoute<'_>) -> Result<(), String> {
    let value = serde_json::to_string(&Binding {
        owner: route.owner.clone(),
        scope_ref: route.scope_ref.to_owned(),
        epoch: route.epoch,
        native: route.native.clone(),
    })
    .map_err(string)?;
    state::set_harness_state(
        conn,
        AGENT_SEGMENT,
        &scope_key(route),
        &route.epoch.to_string(),
        now(),
    )
    .map_err(string)?;
    state::set_harness_state(
        conn,
        AGENT_SEGMENT,
        &binding_key(route.agent),
        &value,
        now(),
    )
    .map_err(string)
}

/// Internal history state is written only while holding the history lease.
pub fn is_reserved_state_key(key: &str) -> bool {
    ["undo.binding.", "undo.scope.", "undo.alias."]
        .iter()
        .any(|prefix| key.starts_with(prefix))
}

fn scope_key(route: &HeadRoute<'_>) -> String {
    let key = serde_json::json!([route.agent, route.owner, route.scope_ref]);
    format!("undo.scope.{key}")
}

fn binding(conn: &Connection, agent: &str) -> Result<Option<Binding>, String> {
    state::get_harness_state(conn, AGENT_SEGMENT, &binding_key(agent))
        .map_err(string)?
        .map(|value| serde_json::from_str(&value).map_err(string))
        .transpose()
}

fn seen_epoch(conn: &Connection, key: &str) -> Result<Option<u64>, String> {
    state::get_harness_state(conn, AGENT_SEGMENT, key)
        .map_err(string)?
        .map(|value| value.parse().map_err(string))
        .transpose()
}

fn now() -> i64 {
    (super::current_timestamp() as i64).saturating_mul(1_000)
}

impl Namespace {
    pub fn is_bound_session(session: &str) -> bool {
        !session.trim().is_empty()
            && !matches!(session, "__default__" | "unbound")
            && !session.contains('\0')
    }

    pub fn native(harness: &Harness, session: &str) -> Self {
        Self {
            segment: harness.storage_segment(),
            session: session.to_owned(),
        }
    }

    pub fn agent(agent: &str) -> Self {
        Self {
            segment: AGENT_SEGMENT.to_owned(),
            session: agent.to_owned(),
        }
    }
}

impl super::BackupStore {
    /// Give a store that no route has configured yet its place on disk. After a
    /// restart, a recovered background job can save a file before any chat
    /// binds; kept in memory only, the entry would be dropped by that bind.
    pub fn select_storage_before_configure(
        &mut self,
        dir: PathBuf,
        harness: crate::harness::Harness,
        ttl_hours: u32,
        db: Arc<DbMutex>,
        project_key: String,
    ) {
        if self.storage_dir.is_some() {
            return;
        }
        self.set_db_harness(harness.clone());
        self.set_storage_dir_for_harness(dir, harness, ttl_hours);
        self.set_db_project_key(project_key);
        self.set_db_pool(db);
    }

    /// Where agent histories are kept and which database binds chats to them.
    pub fn agent_history_storage(&self) -> Option<(PathBuf, Arc<DbMutex>)> {
        let db = self.db_pool.read().ok()?.clone()?;
        Some((self.storage_dir.clone()?, db))
    }
}

#[derive(Clone)]
pub struct RequestNamespace {
    segment: String,
    session: Option<(String, String)>,
    read_only: bool,
}

impl RequestNamespace {
    /// Carry the issuing route's storage selection to a detached no-backup operation.
    pub fn capture() -> Option<Self> {
        REQUEST.with(|slot| slot.borrow().clone())
    }

    pub fn run<R>(selection: Option<Self>, run: impl FnOnce() -> R) -> R {
        with_request(selection, run)
    }
}

thread_local! {
    static REQUEST: RefCell<Option<RequestNamespace>> = const { RefCell::new(None) };
}

struct RequestScope(Option<RequestNamespace>);

impl Drop for RequestScope {
    fn drop(&mut self) {
        REQUEST.with(|slot| slot.replace(self.0.take()));
    }
}

fn with_request<R>(request: Option<RequestNamespace>, run: impl FnOnce() -> R) -> R {
    let _scope = RequestScope(REQUEST.with(|slot| slot.replace(request)));
    run()
}

/// A root shares stores across routes. Use the issuing route's harness rather
/// than whichever one configured the root last.
pub fn with_request_harness<R>(harness: &str, run: impl FnOnce() -> R) -> R {
    with_request(
        harness
            .parse::<Harness>()
            .ok()
            .map(|harness| RequestNamespace {
                segment: harness.storage_segment(),
                session: None,
                read_only: false,
            }),
        run,
    )
}

fn with_selected_request<R>(
    native: &Namespace,
    selected: &Namespace,
    read_only: bool,
    run: impl FnOnce() -> R,
) -> R {
    with_request(
        Some(RequestNamespace {
            segment: selected.segment.clone(),
            session: Some((native.session.clone(), selected.session.clone())),
            read_only,
        }),
        run,
    )
}

pub(crate) fn active_session() -> Option<String> {
    REQUEST.with(|slot| Some(slot.borrow().as_ref()?.session.as_ref()?.1.clone()))
}

pub(crate) fn request_is_read_only() -> bool {
    REQUEST.with(|slot| {
        slot.borrow()
            .as_ref()
            .is_some_and(|request| request.read_only)
    })
}

pub(crate) fn request_harness_segment() -> Option<String> {
    REQUEST.with(|slot| {
        slot.borrow()
            .as_ref()
            .map(|request| request.segment.clone())
    })
}

pub(crate) fn request_session(native: &str) -> Result<Cow<'_, str>, crate::error::AftError> {
    REQUEST.with(|slot| {
        let current = slot.borrow();
        match current
            .as_ref()
            .and_then(|request| request.session.as_ref())
        {
            Some((bound, selected)) if bound == native => Ok(Cow::Owned(selected.clone())),
            Some(_) => Err(crate::error::AftError::InvalidRequest {
                message: "undo history session does not match the bound route".into(),
            }),
            None => Ok(Cow::Borrowed(native)),
        }
    })
}

pub(crate) fn selected_request_namespace(
    native: &str,
) -> Result<Option<Namespace>, crate::error::AftError> {
    let session = request_session(native)?;
    Ok(REQUEST.with(|slot| {
        let request = slot.borrow();
        request
            .as_ref()
            .filter(|request| request.session.is_some())
            .map(|request| Namespace {
                segment: request.segment.clone(),
                session: session.into_owned(),
            })
    }))
}
