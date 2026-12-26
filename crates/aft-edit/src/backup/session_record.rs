//! Small JSON files beside a session's undo stacks. They go with the session's
//! folder. An AFT that doesn't know one of them doesn't read or change it.

use std::path::Path;

use serde::de::DeserializeOwned;
use serde::Serialize;

use crate::durability::{atomic_write, AtomicWriteDurability};
use crate::error::AftError;

/// The record at `path`. One that is missing or can't be read is empty.
pub(super) fn read<T: DeserializeOwned + Default>(path: &Path) -> T {
    match super::read_history_file(path) {
        Ok(bytes) => serde_json::from_slice(&bytes).unwrap_or_else(|error| {
            crate::slog_warn!("unreadable undo record {}: {error}", path.display());
            T::default()
        }),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => T::default(),
        Err(error) => {
            crate::slog_warn!("unreadable undo record {}: {error}", path.display());
            T::default()
        }
    }
}

/// Replace the record at `path`. The write isn't forced to the device: it
/// outlasts AFT, and a power failure can only cost what the record adds, never
/// a backup.
pub(super) fn write<T: Serialize>(path: &Path, record: &T) -> Result<(), AftError> {
    let failed = |error: std::io::Error| AftError::IoError {
        path: path.display().to_string(),
        message: error.to_string(),
    };
    let bytes = serde_json::to_vec(record).map_err(|error| failed(error.into()))?;
    crate::production_storage::refuse_write(path).map_err(failed)?;
    atomic_write(path, &bytes, AtomicWriteDurability::None).map_err(failed)
}
