use super::*;
use crate::db::personal_task_claims::{self, Claim};
use std::sync::{OnceLock, Weak};

/// Shared by the registries using one database. Checking task access must not
/// take SQLite's lock: some checks run while a task's state is locked.
#[derive(Default)]
pub(super) struct Claims(RwLock<HashMap<String, Vec<Claim>>>);

impl Claims {
    fn remember(&self, rows: Vec<Claim>) {
        let mut claims = self.0.write().unwrap_or_else(|e| e.into_inner());
        for row in rows {
            let entries = claims.entry(row.task.clone()).or_default();
            entries.retain(|entry| entry.harness != row.harness || entry.session != row.session);
            entries.push(row);
        }
    }
}

static STORES: OnceLock<Mutex<HashMap<PathBuf, Weak<Claims>>>> = OnceLock::new();

impl BgTaskRegistry {
    pub(super) fn load_personal_task_claims(&self, conn: &rusqlite::Connection) {
        let index = if let Some(path) = conn.path().filter(|path| !path.is_empty()) {
            let mut stores = STORES
                .get_or_init(Default::default)
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            stores.retain(|_, claims| claims.strong_count() > 0);
            let entry = stores.entry(path.into()).or_default();
            entry.upgrade().unwrap_or_else(|| {
                let index = Arc::new(Claims::default());
                *entry = Arc::downgrade(&index);
                index
            })
        } else {
            Arc::new(Claims::default())
        };
        if let Ok(rows) = personal_task_claims::owners(conn, None) {
            index.remember(rows);
        }
        *self
            .inner
            .personal_task_claims
            .write()
            .unwrap_or_else(|e| e.into_inner()) = Some(index);
    }

    /// Only the service bind calls this, after it installs a marked personal route.
    pub fn adopt_legacy_personal_tasks(
        &self,
        owner: &super::super::TaskIdentity,
    ) -> Result<(), String> {
        let Some(principal) = owner.principal.as_deref() else {
            return Ok(());
        };
        let pool = self
            .inner
            .db_pool
            .read()
            .map_err(|e| e.to_string())?
            .clone();
        let index = self
            .inner
            .personal_task_claims
            .read()
            .map_err(|e| e.to_string())?
            .clone();
        let Some((pool, index)) = pool.zip(index) else {
            return Ok(());
        };
        let rows = {
            let conn = pool.lock().map_err(|e| e.to_string())?;
            personal_task_claims::claim(&conn, &owner.harness, &owner.session, principal)
                .map_err(|e| e.to_string())?;
            personal_task_claims::owners(&conn, Some((&owner.harness, &owner.session)))
                .map_err(|e| e.to_string())?
        };
        let task_ids: Vec<_> = rows.iter().map(|row| row.task.clone()).collect();
        index.remember(rows);
        // A terminal task may already be queued from configure's recovery.
        // A completion arriving after the claim reads the effective owner when it queues.
        let claimed: HashMap<_, _> = task_ids
            .into_iter()
            .filter_map(|task| {
                self.task_launching_identity(&owner.session, &task)
                    .map(|identity| (task, identity))
            })
            .collect();
        let mut completions = self.inner.completions.lock().map_err(|e| e.to_string())?;
        for completion in completions
            .iter_mut()
            .filter(|completion| completion.session_id == owner.session)
        {
            if let Some(identity) = claimed.get(&completion.task_id) {
                completion.launching_identity = Some(identity.clone());
            }
        }
        Ok(())
    }

    pub(super) fn claimed_owner(
        &self,
        original: Option<&super::super::TaskIdentity>,
        harness: Option<&str>,
        session: &str,
        task: &str,
        started_at: u64,
    ) -> Option<super::super::TaskIdentity> {
        if original.is_some_and(|owner| owner.principal.as_deref() != Some("direct")) {
            return None;
        }
        let started_at = i64::try_from(started_at).ok()?;
        let index = self.inner.personal_task_claims.read().ok()?.clone()?;
        let claims = index.0.read().ok()?;
        let entries = claims.get(task)?;
        let fallback;
        let harness = match harness.or_else(|| original.map(|owner| owner.harness.as_str())) {
            Some(harness) => harness,
            None => {
                fallback = self.db_harness_for_session(session)?;
                &fallback
            }
        };
        let claim = entries.iter().find(|row| {
            row.started_at == started_at && row.session == session && row.harness == harness
        })?;
        Some(super::super::TaskIdentity {
            principal: Some(claim.principal.clone()),
            harness: claim.harness.clone(),
            session: claim.session.clone(),
        })
    }

    pub(super) fn has_personal_claim(&self, session: &str, task: &str) -> bool {
        self.inner
            .personal_task_claims
            .read()
            .ok()
            .and_then(|index| index.clone())
            .is_some_and(|index| {
                index.0.read().is_ok_and(|claims| {
                    claims
                        .get(task)
                        .is_some_and(|rows| rows.iter().any(|row| row.session == session))
                })
            })
    }

    pub(in crate::bash_background) fn metadata_effective_owner(
        &self,
        task: &PersistedTask,
    ) -> Option<super::super::TaskIdentity> {
        self.claimed_owner(
            task.launching_identity.as_ref(),
            task.harness.as_deref(),
            &task.session_id,
            &task.task_id,
            task.started_at,
        )
        .or_else(|| task.launching_identity.clone())
    }

    pub(in crate::bash_background) fn task_effective_owner(
        &self,
        task: &BgTask,
    ) -> Option<super::super::TaskIdentity> {
        self.claimed_owner(
            task.launching_identity.as_ref(),
            task.db_harness.as_deref(),
            &task.session_id,
            &task.task_id,
            task.recorded_started_at,
        )
        .or_else(|| task.launching_identity.clone())
    }

    pub(super) fn metadata_allows_current(&self, task: &PersistedTask) -> bool {
        super::super::TaskIdentity::allows_current(self.metadata_effective_owner(task).as_ref())
    }
}
