//! The part of the reader floor that `ck upgrade --undo` reads.
//!
//! `<storage root>/format-floor.json` names the formats whose files an undo
//! does not put back:
//!
//! ```json
//! {"floors": {"backup_meta": 5, "bash_task": 7}}
//! ```
//!
//! `ck` compares it with the numbers the older release declares in its release
//! manifest and refuses an undo that would leave a program in front of files
//! it can't read. `aft.db` is absent on purpose: undo restores that file, so
//! its number goes down again. The file's shape is set by `ck`'s contract,
//! which is why it is separate from `reader-floor.json`.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use serde_json::{Map, Value};

use super::{FloorError, ReaderFloor};
use crate::persisted_format::PersistedStore;

pub const FORMAT_FLOOR_FILE: &str = "format-floor.json";

/// Stores whose files an upgrade undo leaves as the newer program wrote them.
const STORES: [PersistedStore; 2] = [PersistedStore::BackupMeta, PersistedStore::BashTask];

/// `ck` reads floor values as positive 32-bit signed integers and treats any
/// other value as a malformed file, which blocks every undo.
const MAX_VALUE: u64 = i32::MAX as u64;

pub fn format_floor_path(storage_root: &Path) -> PathBuf {
    storage_root.join(FORMAT_FLOOR_FILE)
}

pub(super) fn covers(store: PersistedStore) -> bool {
    STORES.contains(&store)
}

/// Bring the file up to `floor` for every store it covers. The caller holds the
/// reader-floor lock. Values only rise, and keys this build doesn't know stay.
/// A file in any other shape is left as it is and reported as an error, so the
/// caller doesn't write a format `ck` was never told about.
pub(super) fn raise_to(storage_root: &Path, floor: &ReaderFloor) -> Result<(), FloorError> {
    let path = format_floor_path(storage_root);
    let mut document = read(&path)?;
    let floors = document
        .entry("floors")
        .or_insert_with(|| Value::Object(Map::new()))
        .as_object_mut()
        .expect("read accepts only an object under floors");
    let mut changed = false;
    for store in STORES {
        let Some(required) = floor.get(store).filter(|version| *version > 0) else {
            continue;
        };
        if required > MAX_VALUE {
            return Err(unparseable(
                &path,
                format!("{store} needs {required}, above the largest value the file can hold"),
            ));
        }
        let recorded = floors.get(store.name()).and_then(Value::as_u64);
        if recorded.is_none_or(|recorded| recorded < required) {
            floors.insert(store.name().to_string(), required.into());
            changed = true;
        }
    }
    if changed {
        super::write_atomic(&path, &Value::Object(document), false)?;
    }
    Ok(())
}

/// The whole document, or an empty one when the file doesn't exist.
fn read(path: &Path) -> Result<Map<String, Value>, FloorError> {
    let bytes = match fs::read(path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Map::new()),
        Err(error) => {
            return Err(FloorError::Io {
                path: path.to_path_buf(),
                error,
            })
        }
    };
    let document: Map<String, Value> =
        serde_json::from_slice(&bytes).map_err(|error| unparseable(path, error.to_string()))?;
    let floors = document
        .get("floors")
        .and_then(Value::as_object)
        .ok_or_else(|| unparseable(path, "missing floors object".to_string()))?;
    for (name, value) in floors {
        if !value
            .as_u64()
            .is_some_and(|value| (1..=MAX_VALUE).contains(&value))
        {
            return Err(unparseable(
                path,
                format!("floor {name} is not an integer from 1 to {MAX_VALUE}"),
            ));
        }
    }
    Ok(document)
}

fn unparseable(path: &Path, detail: String) -> FloorError {
    FloorError::Unparseable {
        path: path.to_path_buf(),
        detail,
    }
}

/// Whether `error` came from this file rather than from the reader floor.
pub(super) fn caused(error: &FloorError, storage_root: &Path) -> bool {
    let (FloorError::Io { path, .. }
    | FloorError::Unparseable { path, .. }
    | FloorError::NewerSchema { path, .. }
    | FloorError::Lock { path, .. }) = error;
    *path == format_floor_path(storage_root)
}
