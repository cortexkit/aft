pub use aft_db::persisted_format::*;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backup_and_bash_persisted_versions_stay_compatible() {
        assert_eq!(BACKUP_SCHEMA_VERSION, 6);
        assert_eq!(ORDINARY_BACKUP_SCHEMA_VERSION, 5);
        assert_eq!(BASH_TASK_SCHEMA_VERSION, 7);
        assert_eq!(PersistedStore::BackupMeta.supported(), 6);
        assert_eq!(PersistedStore::BackupMeta.written(), 5);
        assert_eq!(PersistedStore::BashTask.supported(), 7);
        assert_eq!(PersistedStore::BashTask.written(), 7);
        assert_eq!(crate::backup::SCHEMA_VERSION, 6);
        assert_eq!(crate::backup::ORDINARY_SCHEMA_VERSION, 5);
        assert_eq!(crate::bash_background::persistence::SCHEMA_VERSION, 7);
    }
}
