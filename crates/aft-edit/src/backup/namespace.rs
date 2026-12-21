//! Storage identity for undo and named checkpoints. The route's native identity
//! remains unchanged for tool arguments, grants, replies and task ownership.

mod migration;
mod undo;

use std::borrow::Cow;
use std::cell::RefCell;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex};
use std::time::Duration;

use rusqlite::Connection;
use serde::{Deserialize, Serialize};

use crate::db::{state, DbMutex};
use crate::harness::Harness;

pub(crate) use undo::store as storage_for_namespace;

pub const AGENT_SEGMENT: &str = "agent";
pub const STALE_WRITER: &str =
    "This chat moved to another harness; undo history now lives with the current session.";
pub const HISTORY_UNAVAILABLE: &str = "Undo history is unavailable; try again.";

type Epochs = HashMap<(PathBuf, String), u64>;
static ROUTE_EPOCHS: LazyLock<Mutex<Epochs>> = LazyLock::new(Mutex::default);

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct Namespace {
    pub segment: String,
    pub session: String,
}

#[derive(Clone, Debug)]
pub struct HeadRoute<'a> {
    pub native: Namespace,
    pub agent: &'a str,
    pub epoch: u64,
}

#[derive(Debug)]
pub enum EnterError {
    Stale,
    Unavailable(String),
}

pub struct AgentHistory {
    _guard: crate::fs_lock::LockGuard,
}

impl AgentHistory {
    /// Record a binding immediately, without waiting for its queued storage job.
    pub fn observe_bind(root: &Path, route: &HeadRoute<'_>) {
        Self::newest_observed(root, route);
    }

    fn newest_observed(root: &Path, route: &HeadRoute<'_>) -> u64 {
        let mut epochs = ROUTE_EPOCHS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let epoch = epochs
            .entry((root.to_owned(), route.agent.to_owned()))
            .or_default();
        *epoch = (*epoch).max(route.epoch);
        *epoch
    }

    /// Keep the lease until every write (including undo's file restore and
    /// post-edit backup annotation) finishes. Higher epochs take the same
    /// lease before advancing the fence.
    pub fn enter(
        root: &Path,
        db: &DbMutex,
        route: &HeadRoute<'_>,
        project_key: &str,
        write: bool,
    ) -> Result<Self, EnterError> {
        if write && route.epoch < Self::newest_observed(root, route) {
            return Err(EnterError::Stale);
        }
        let guard = Self::lock(root, route.agent).map_err(EnterError::Unavailable)?;
        let observed = Self::newest_observed(root, route);
        let newest = observe_epoch(db, route.agent, observed).map_err(EnterError::Unavailable)?;
        if write && route.epoch < newest {
            return Err(EnterError::Stale);
        }
        migration::bind(root, db, route, project_key).map_err(EnterError::Unavailable)?;
        Ok(guard)
    }

    pub(crate) fn for_alias(root: &Path, db: &DbMutex, agent: &str) -> Result<Self, String> {
        let guard = Self::lock(root, agent)?;
        migration::resume(root, db, agent)?;
        Ok(guard)
    }

    fn lock(root: &Path, agent: &str) -> Result<Self, String> {
        let dir = root.join(AGENT_SEGMENT).join(".history-locks");
        super::create_private_durable_dir(&dir).map_err(string)?;
        let path = dir.join(super::hash_session(agent));
        let guard = crate::fs_lock::try_acquire(&path, Duration::from_secs(5)).map_err(string)?;
        Ok(Self { _guard: guard })
    }
}

fn string(error: impl std::fmt::Display) -> String {
    error.to_string()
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

fn observe_epoch(db: &DbMutex, agent: &str, observed: u64) -> Result<u64, String> {
    let conn = db.lock().map_err(string)?;
    let key = format!("undo.epoch.{agent}");
    let newest = state::get_harness_state(&conn, AGENT_SEGMENT, &key)
        .map_err(string)?
        .map(|epoch| epoch.parse::<u64>())
        .transpose()
        .map_err(string)?;
    if let Some(newest) = newest.filter(|epoch| *epoch >= observed) {
        return Ok(newest);
    }
    state::set_harness_state(&conn, AGENT_SEGMENT, &key, &observed.to_string(), now())
        .map_err(string)?;
    Ok(observed)
}

fn now() -> i64 {
    (super::current_timestamp() as i64).saturating_mul(1_000)
}

impl Namespace {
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
            }),
        run,
    )
}

/// Only authenticated route ingress may install an agent namespace.
pub fn with_agent_request<R>(native_session: &str, agent: &str, run: impl FnOnce() -> R) -> R {
    with_request(
        Some(RequestNamespace {
            segment: AGENT_SEGMENT.to_owned(),
            session: Some((native_session.to_owned(), agent.to_owned())),
        }),
        run,
    )
}

pub(crate) fn request_harness_segment() -> Option<String> {
    REQUEST.with(|slot| {
        slot.borrow()
            .as_ref()
            .map(|request| request.segment.clone())
    })
}

pub(crate) fn request_session(native: &str) -> Cow<'_, str> {
    REQUEST.with(|slot| {
        let current = slot.borrow();
        match current
            .as_ref()
            .and_then(|request| request.session.as_ref())
        {
            Some((bound, agent)) if bound == native => Cow::Owned(agent.clone()),
            _ => Cow::Borrowed(native),
        }
    })
}

pub(crate) fn request_agent_namespace(native: &str) -> Option<Namespace> {
    match request_session(native) {
        Cow::Owned(agent) => Some(Namespace::agent(&agent)),
        Cow::Borrowed(_) => None,
    }
}
