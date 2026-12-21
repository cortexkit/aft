//! Storage identity for undo and named checkpoints. The route's native identity
//! remains unchanged for tool arguments, grants, replies and task ownership.

mod migration;
mod undo;

use std::borrow::Cow;
use std::cell::RefCell;
use std::path::Path;
use std::time::{Duration, Instant};

use rusqlite::Connection;
use serde::{Deserialize, Serialize};

use crate::db::{state, DbMutex};
use crate::harness::Harness;

pub(crate) use undo::store as storage_for_namespace;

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

#[derive(Debug)]
pub enum EnterError {
    Stale,
    Unavailable(String),
}

pub struct AgentHistory {
    _guard: std::fs::File,
    namespace: Namespace,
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

impl AgentHistory {
    /// Drain admitted writes before registering a replacement. A failed
    /// registration leaves the previous binding in charge of history.
    pub fn register(
        root: &Path,
        db: &DbMutex,
        route: &HeadRoute<'_>,
        register_scope: impl FnOnce() -> Result<(), String>,
    ) -> Result<(), EnterError> {
        let _guard =
            lock(root, route.agent, true, request_deadline()).map_err(EnterError::Unavailable)?;
        let key = binding_key(route.agent);
        let scope = scope_key(route);
        {
            let conn = db
                .lock()
                .map_err(|error| EnterError::Unavailable(string(error)))?;
            let current = binding(&conn, route.agent).map_err(EnterError::Unavailable)?;
            if let Some(current) = current {
                let stale = if current.same_scope(route) {
                    route.epoch < current.epoch
                } else {
                    state::get_harness_state(&conn, AGENT_SEGMENT, &scope)
                        .map_err(|error| EnterError::Unavailable(string(error)))?
                        .is_some()
                };
                if stale {
                    return Err(EnterError::Stale);
                }
            }
        }
        register_scope().map_err(EnterError::Unavailable)?;
        let conn = db
            .lock()
            .map_err(|error| EnterError::Unavailable(string(error)))?;
        let value = serde_json::to_string(&Binding {
            owner: route.owner.clone(),
            scope_ref: route.scope_ref.to_owned(),
            epoch: route.epoch,
            native: route.native.clone(),
        })
        .map_err(|error| EnterError::Unavailable(string(error)))?;
        durable_transaction(&conn, |tx| {
            state::set_harness_state(tx, AGENT_SEGMENT, &scope, &route.epoch.to_string(), now())
                .map_err(string)?;
            state::set_harness_state(tx, AGENT_SEGMENT, &key, &value, now()).map_err(string)
        })
        .map_err(EnterError::Unavailable)
    }

    /// Keep the lease through the history operation, including post-edit
    /// annotations; reads never register a route or start a migration.
    pub fn enter(
        root: &Path,
        db: &DbMutex,
        route: &HeadRoute<'_>,
        write: bool,
    ) -> Result<Self, EnterError> {
        let guard =
            lock(root, route.agent, write, request_deadline()).map_err(EnterError::Unavailable)?;
        let conn = db
            .lock()
            .map_err(|error| EnterError::Unavailable(string(error)))?;
        if write {
            let active = binding(&conn, route.agent)
                .map_err(EnterError::Unavailable)?
                .ok_or_else(|| {
                    EnterError::Unavailable("head history registration is not ready".into())
                })?;
            if !active.matches(route) {
                return Err(EnterError::Stale);
            }
        }
        let agent = Namespace::agent(route.agent);
        let namespace = match bound_agent(&conn, &route.native).map_err(EnterError::Unavailable)? {
            Some(owner) if owner == route.agent => agent,
            Some(_) => {
                return Err(EnterError::Unavailable(
                    "native session belongs to another agent".into(),
                ))
            }
            None => route.native.clone(),
        };
        Ok(Self {
            _guard: guard,
            namespace,
        })
    }

    pub fn migrate(
        root: &Path,
        db: &DbMutex,
        route: &HeadRoute<'_>,
        project_key: &str,
        deadline: Instant,
        max_depth: usize,
    ) -> Result<(), EnterError> {
        let _budget = crate::bounded_io::enter(Some(
            crate::bounded_io::Budget::after(deadline.saturating_duration_since(Instant::now()))
                .capped(deadline),
        ));
        migration::bind_before(root, db, route, project_key, deadline, max_depth)
            .map_err(EnterError::Unavailable)
    }

    pub fn run<R>(&self, native: &Namespace, read_only: bool, run: impl FnOnce() -> R) -> R {
        with_selected_request(native, &self.namespace, read_only, run)
    }

    pub(crate) fn for_alias(root: &Path, agent: &str) -> Result<Self, String> {
        let guard = lock(root, agent, true, request_deadline())?;
        Ok(Self {
            _guard: guard,
            namespace: Namespace::agent(agent),
        })
    }
}

pub(crate) fn refuse_pending_migration(dir: &Path) -> std::io::Result<()> {
    if migration::pending(dir)? {
        return Err(std::io::Error::other(
            "undo namespace has an interrupted migration",
        ));
    }
    Ok(())
}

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

fn request_deadline() -> Instant {
    crate::bounded_io::current().map_or_else(
        || Instant::now() + Duration::from_secs(2),
        |budget| budget.deadline,
    )
}

fn lock(root: &Path, agent: &str, write: bool, deadline: Instant) -> Result<std::fs::File, String> {
    let dir = root.join(AGENT_SEGMENT).join(".history-locks");
    super::create_private_durable_dir(&dir).map_err(string)?;
    let path = dir.join(super::hash_session(agent));
    crate::production_storage::refuse_write(&path).map_err(string)?;
    let mut options = crate::private_storage::options();
    options.read(true).write(true).create(true).truncate(false);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW);
    }
    let file = options.open(&path).map_err(string)?;
    loop {
        match if write {
            file.try_lock()
        } else {
            file.try_lock_shared()
        } {
            Ok(()) => return Ok(file),
            Err(std::fs::TryLockError::WouldBlock) => {}
            Err(std::fs::TryLockError::Error(error)) => return Err(string(error)),
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err("agent history lease stayed busy".into());
        }
        std::thread::sleep(remaining.min(Duration::from_millis(10)));
    }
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
        let tx = conn.unchecked_transaction().map_err(string)?;
        let value = write(&tx)?;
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

fn set_alias(conn: &Connection, native: &Namespace, agent: &str) -> Result<(), String> {
    state::set_harness_state(conn, AGENT_SEGMENT, &alias_key(native), agent, now()).map_err(string)
}

fn binding_key(agent: &str) -> String {
    format!("undo.binding.{agent}")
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

fn is_current(conn: &Connection, route: &HeadRoute<'_>) -> Result<bool, String> {
    Ok(binding(conn, route.agent)?.is_some_and(|active| active.matches(route)))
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

struct RequestNamespace {
    segment: String,
    session: Option<(String, String)>,
    read_only: bool,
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
