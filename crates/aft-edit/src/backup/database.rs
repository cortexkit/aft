//! The backup store's use of the shared aft.db handle.

use std::path::Path;
use std::sync::Arc;
use std::time::Instant;

use super::{
    backup_row_for_db, latency, lock_before, BackupEntry, BackupStore, DbMirrorContext, MIRROR_WAIT,
};
use crate::db::damage::{known, met_here, PART_REFUSAL};
use crate::db::DbMutex;
use crate::error::AftError;

impl BackupStore {
    pub fn uses_db_pool(&self, conn: &Arc<DbMutex>) -> bool {
        self.db_pool
            .read()
            .is_ok_and(|slot| slot.as_ref().is_some_and(|pool| Arc::ptr_eq(pool, conn)))
    }

    pub fn clear_db_pool(&self) {
        if let Ok(mut slot) = self.db_pool.write() {
            *slot = None;
        }
        self.clear_db_mirror_sync();
    }

    pub(super) fn db_pool_and_harness(&self) -> Option<(Arc<DbMutex>, String)> {
        let pool = self.db_pool.read().ok().and_then(|slot| slot.clone())?;
        let harness = self.effective_db_harness()?;
        Some((pool, harness))
    }

    /// Once a part of aft.db is known to be damaged, try the new row before the
    /// copy is stored. Otherwise each refused edit would leave a copy behind, and
    /// with enough of them the oldest real copies would be dropped.
    pub(super) fn try_row_if_damaged(
        &self,
        session: &str,
        key: &Path,
        entry: &BackupEntry,
    ) -> Result<(), AftError> {
        let Some((pool, harness)) = self.db_pool_and_harness() else {
            return Ok(());
        };
        let database = pool.storage_dir().map(|dir| dir.join("aft.db"));
        if database.and_then(|path| known(&path)).is_none() {
            return Ok(());
        }
        let before = met_here();
        // The edit waits here, so a busy database gets no more time than the
        // copy's row does later. That write still notices the damage.
        let deadline = Instant::now() + MIRROR_WAIT;
        if let Ok(Some(conn)) = lock_before(&pool, deadline) {
            let context = DbMirrorContext {
                harness: &harness,
                session,
                project_key: "",
                file_path: &key.display().to_string(),
                path_hash: &Self::path_hash(key),
            };
            latency::set_mirror_busy_timeout(
                &conn,
                deadline.saturating_duration_since(Instant::now()),
            );
            // Only damage counts here. Dropping the transaction takes the row back.
            if let Ok(tx) = conn.unchecked_transaction() {
                let _ = crate::db::backups::insert_backup(&tx, &backup_row_for_db(entry, &context));
            }
            let _ = conn.busy_timeout(crate::db::STEADY_BUSY_TIMEOUT);
        }
        self.refuse_met_damage(before)
    }

    /// Writing the new backup's row can meet a damaged part of aft.db. The edit
    /// waits for its backup, so an error here keeps the file unchanged. `before`
    /// is [`met_here`] from before the write.
    pub(super) fn refuse_met_damage(&self, before: u64) -> Result<(), AftError> {
        if met_here() == before {
            return Ok(());
        }
        let pool = self.db_pool.read().ok().and_then(|slot| slot.clone());
        Err(AftError::IoError {
            path: pool
                .and_then(|pool| Some(pool.storage_dir()?.join("aft.db").display().to_string()))
                .unwrap_or_else(|| "aft.db".into()),
            message: PART_REFUSAL.into(),
        })
    }
}
