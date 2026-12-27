use std::ffi::OsStr;
use std::io::Read as _;

use super::causes;
use aft_base::pinned_dir::PinnedDir;
use aft_db::persisted_format::PersistedStore;
use aft_db::reader_floor::{self, FloorError, FLOOR_FILE, FLOOR_SCHEMA};
use cortexkit_doctor::{Finding, PathCategory, Severity};

// Real reader floors are only a few hundred bytes. Skip oversized files so
// the quick check stays bounded even if the floor contains unrelated data.
const FLOOR_LIMIT: u64 = 1024 * 1024;

pub(super) fn finding(module: &PinnedDir) -> Option<Finding> {
    let path = reader_floor::floor_path(module.path());
    let mut bytes = Vec::new();
    module
        .open_file(OsStr::new(FLOOR_FILE), false)
        .ok()?
        .take(FLOOR_LIMIT + 1)
        .read_to_end(&mut bytes)
        .ok()?;
    if bytes.len() as u64 > FLOOR_LIMIT {
        return None;
    }
    let (required, supported, cause) = match reader_floor::parse(&path, &bytes) {
        Ok(floor) => {
            // Startup lowers an entry that asks for more than the database
            // itself, so such an entry is no problem to report.
            let refusals = reader_floor::standing_refusals(module.path(), &floor);
            let refusal = refusals
                .iter()
                .find(|refusal| refusal.store == PersistedStore::AftDb)
                .or_else(|| refusals.first())?;
            let cause = match refusal.store {
                PersistedStore::AftDb
                | PersistedStore::CallgraphStore
                | PersistedStore::ViewsV3Registry => cortexkit_store::causes::database_newer("aft"),
                PersistedStore::SearchIndex
                | PersistedStore::SemanticIndex
                | PersistedStore::SemanticSegment => aft::subc::index_from_newer_version(),
                PersistedStore::SymbolCache
                | PersistedStore::SymbolExtraction
                | PersistedStore::ArtifactOwner
                | PersistedStore::BackupMeta
                | PersistedStore::BashTask
                | PersistedStore::ViewsV3Store => causes::make(causes::DATA_FORMAT_NEEDS_UPDATE),
            };
            (refusal.found, refusal.supported, cause)
        }
        Err(FloorError::NewerSchema { found, .. }) => (
            found,
            FLOOR_SCHEMA,
            causes::make(causes::DATA_FORMAT_NEEDS_UPDATE),
        ),
        Err(FloorError::Unparseable { .. }) => {
            const PREFIX: &str = "AFT can't read its data format file ";
            const SUFFIX: &str = ", so AFT can't start.";
            let display =
                super::display_path(&path, "$XDG_DATA_HOME/cortexkit/aft/reader-floor.json");
            let cause = causes::with_name(
                causes::make(causes::DATA_FORMAT_FILE_UNREADABLE),
                "path",
                &display,
            );
            let display = super::shorten(&display, 200 - PREFIX.len() - SUFFIX.len());
            return Some(super::finding(
                "store.floor_unreadable",
                Severity::Error,
                format!("{PREFIX}{display}{SUFFIX}"),
                super::path_evidence("path", PathCategory::Data, &path)
                    .into_iter()
                    .collect(),
                cause,
            ));
        }
        // Startup retries an I/O failure rather than refusing any store.
        Err(_) => return None,
    };
    Some(super::finding(
        "store.newer_than_program",
        Severity::Error,
        format!("AFT's data needs a newer AFT (data format {required}; this AFT reads up to {supported}). Run `ck upgrade` to install the newest release."),
        Vec::new(),
        cause,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn doctor_floor_absent_with_no_refusal() {
        let home = tempfile::tempdir().unwrap();
        let path = reader_floor::floor_path(home.path());
        let module = PinnedDir::open(home.path()).unwrap();
        assert!(finding(&module).is_none());
        std::fs::write(
            &path,
            serde_json::json!({
                "floor_schema": FLOOR_SCHEMA,
                "stores": {"aft.db": PersistedStore::AftDb.supported(), "unknown": u64::MAX},
            })
            .to_string(),
        )
        .unwrap();
        assert!(finding(&module).is_none());

        std::fs::remove_file(&path).unwrap();
        std::fs::create_dir(path).unwrap();
        assert!(
            finding(&module).is_none(),
            "I/O errors do not refuse stores"
        );
    }

    #[test]
    fn doctor_floor_prefers_aft_db_then_first_refusing_store() {
        let home = tempfile::tempdir().unwrap();
        let path = reader_floor::floor_path(home.path());
        let module = PinnedDir::open(home.path()).unwrap();
        let db = PersistedStore::AftDb.supported();
        let search = PersistedStore::SearchIndex.supported();
        let required = u64::MAX;
        // An empty file has no schema number that could overrule the floor.
        std::fs::write(home.path().join("aft.db"), b"").unwrap();
        for (db_floor, supported) in [(required, db), (u64::from(db), search)] {
            std::fs::write(
                &path,
                serde_json::json!({
                    "floor_schema": FLOOR_SCHEMA,
                    "stores": {"aft.db": db_floor, "search": required, "semantic": required},
                })
                .to_string(),
            )
            .unwrap();
            let finding = finding(&module).unwrap();
            assert_eq!(finding.id().as_str(), "store.newer_than_program");
            assert_eq!(finding.severity(), Severity::Error);
            assert_eq!(finding.summary(), format!("AFT's data needs a newer AFT (data format {required}; this AFT reads up to {supported}). Run `ck upgrade` to install the newest release."));
        }
        assert_eq!(std::fs::read_dir(home.path()).unwrap().count(), 2);
    }

    #[test]
    fn doctor_floor_accepts_a_database_restored_by_an_upgrade_undo() {
        let home = tempfile::tempdir().unwrap();
        let path = reader_floor::floor_path(home.path());
        let module = PinnedDir::open(home.path()).unwrap();
        let supported = PersistedStore::AftDb.supported();
        let contents = serde_json::json!({
            "floor_schema": FLOOR_SCHEMA,
            "stores": {"aft.db": supported + 1},
        })
        .to_string();
        std::fs::write(&path, &contents).unwrap();
        assert!(finding(&module).is_none(), "no database");
        let conn = aft_db::db::open(&home.path().join("aft.db")).unwrap();
        drop(conn);
        assert!(finding(&module).is_none(), "restored database");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), contents);

        let conn = aft_db::db::open(&home.path().join("aft.db")).unwrap();
        conn.execute("UPDATE schema_version SET version = version + 1", [])
            .unwrap();
        drop(conn);
        let finding = finding(&module).unwrap();
        assert_eq!(finding.id().as_str(), "store.newer_than_program");
    }

    #[test]
    fn doctor_floor_reports_newer_schema_before_checking_store_values() {
        let home = tempfile::tempdir().unwrap();
        let next = FLOOR_SCHEMA + 1;
        std::fs::write(
            reader_floor::floor_path(home.path()),
            format!(r#"{{"floor_schema":{next}}}"#),
        )
        .unwrap();
        let finding = finding(&PinnedDir::open(home.path()).unwrap()).unwrap();
        assert_eq!(finding.id().as_str(), "store.newer_than_program");
        assert_eq!(finding.summary(), format!("AFT's data needs a newer AFT (data format {next}; this AFT reads up to {FLOOR_SCHEMA}). Run `ck upgrade` to install the newest release."));
    }

    #[test]
    fn doctor_floor_malformed_or_unparseable_refuses_without_disclosing_store_data() {
        let home = tempfile::tempdir().unwrap();
        let path = reader_floor::floor_path(home.path());
        let module = PinnedDir::open(home.path()).unwrap();
        for contents in [
            b"invalid JSON".as_slice(),
            b"\xff",
            br#"{"floor_schema":1,"stores":{"private":false}}"#,
        ] {
            std::fs::write(&path, contents).unwrap();
            let finding = finding(&module).unwrap();
            assert_eq!(finding.id().as_str(), "store.floor_unreadable");
            assert_eq!(finding.severity(), Severity::Error);
            assert!(finding
                .summary()
                .starts_with("AFT can't read its data format file "));
            assert!(finding.summary().ends_with(", so AFT can't start."));
            assert!(!finding.summary().contains("private"));
            assert_eq!(finding.evidence()[0].name(), "path");
        }
    }
}
