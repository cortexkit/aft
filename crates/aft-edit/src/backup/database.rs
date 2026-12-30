//! The backup store's use of the shared aft.db handle.

use std::sync::Arc;

use super::BackupStore;
use crate::db::DbMutex;
use crate::error::AftError;

impl BackupStore {
    pub fn uses_db_pool(&self, conn: &Arc<DbMutex>) -> bool {
        self.db_pool
            .read()
            .is_ok_and(|slot| slot.as_ref().is_some_and(|pool| Arc::ptr_eq(pool, conn)))
    }

    pub(super) fn db_pool_and_harness(&self) -> Option<(Arc<DbMutex>, String)> {
        let pool = self.db_pool.read().ok().and_then(|slot| slot.clone())?;
        let harness = self.effective_db_harness()?;
        Some((pool, harness))
    }

    /// Writing the new backup's row can be what finds aft.db damaged. The edit
    /// waits for its backup, so an error here keeps the file unchanged.
    pub(super) fn refuse_damaged_database(&self) -> Result<(), AftError> {
        let pool = self.db_pool.read().ok().and_then(|slot| slot.clone());
        match pool.filter(|pool| pool.is_damaged()) {
            Some(pool) => Err(AftError::IoError {
                path: pool
                    .storage_dir()
                    .map(|dir| dir.join("aft.db").display().to_string())
                    .unwrap_or_default(),
                message: crate::db::damage::REFUSAL.into(),
            }),
            None => Ok(()),
        }
    }
}
