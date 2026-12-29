//! Compare the same native mutations in fresh and reopened isolated stores.
//! Run with `cargo run --release -p agent-file-tools --example local_history_workload`.

#![allow(clippy::print_stdout)]

use std::error::Error;
use std::fmt::Write as _;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};
use std::sync::Arc;
use std::time::Instant;

use aft::backup::boundary::with_history_admission;
use aft::config::Config;
use aft::context::AppContext;
use aft::db::{self, DbMutex};
use aft::harness::Harness;
use aft::protocol::{RawRequest, Response};
use aft::write_ledger::{self, Domain};
use aft_base::private_storage::sqlite_integer::read_u64;
use serde_json::{json, Value};

type Result<T> = std::result::Result<T, Box<dyn Error>>;
type Handler = fn(&RawRequest, &AppContext) -> Response;

const RUNS: usize = 5;
const SMALL_FILES: usize = 20;
const PATCH_FILES: usize = 5;
const TREE_FILES: usize = 50;
const BOUNDARY: &str = "history-boundary.json";
const SESSION: &str = "local-history-workload";

fn ensure(ok: bool, message: impl Into<String>) -> Result<()> {
    if ok {
        Ok(())
    } else {
        Err(io::Error::other(message.into()).into())
    }
}

fn main() -> ExitCode {
    match entry() {
        Ok(valid) => ExitCode::from(u8::from(!valid)),
        Err(error) => {
            println!("{}", json!({"valid": false, "error": error.to_string()}));
            ExitCode::FAILURE
        }
    }
}

fn entry() -> Result<bool> {
    let args = std::env::args_os().skip(1).collect::<Vec<_>>();
    if args.is_empty() {
        // Cargo sets this for `cargo run`.
        let manifest = std::env::var_os("CARGO_MANIFEST_DIR")
            .ok_or_else(|| io::Error::other("run this with `cargo run --example`"))?;
        let parent = Path::new(&manifest).join("../../target");
        fs::create_dir_all(&parent)?;
        let parent = fs::canonicalize(parent)?;
        ensure(
            !aft_base::system_temp::is_system_temp_path(&parent),
            "run from a checkout outside the system temp directory",
        )?;
        let fixture = tempfile::Builder::new()
            .prefix("local-history-workload-")
            .tempdir_in(parent)?;
        let mut valid = true;
        for state in ["on", "off"] {
            let root = fixture.path().join(state);
            fs::create_dir(&root)?;
            for age in ["fresh", "reopened"] {
                // Start a new process, but keep the same store for the reopened runs.
                valid &= Command::new(std::env::current_exe()?)
                    .env_remove("AFT_STORAGE_DIR")
                    .arg(&root)
                    .args([state, age])
                    .status()?
                    .success();
            }
        }
        return Ok(valid);
    }
    match args.as_slice() {
        [root, state, age]
            if matches!(state.to_str(), Some("on" | "off"))
                && matches!(age.to_str(), Some("fresh" | "reopened")) =>
        {
            run_batch(Path::new(root), state == "on", age == "reopened")
        }
        _ => Err(io::Error::other("run the example without arguments").into()),
    }
}

struct Workload {
    ctx: AppContext,
    db: Arc<DbMutex>,
    project: PathBuf,
    storage: PathBuf,
    enabled: bool,
}

impl Workload {
    fn new(root: &Path, enabled: bool) -> Result<Self> {
        let project = root.join("project");
        let storage = root.join("store");
        fs::create_dir_all(&project)?;
        fs::create_dir_all(&storage)?;
        let config = Config {
            project_root: Some(project.clone()),
            storage_dir: Some(storage.clone()),
            harness: Some(Harness::Opencode),
            ..Config::default()
        };
        let ctx = AppContext::new(Box::new(aft::parser::TreeSitterProvider::new()), config);
        let conn = db::open(&storage.join("aft.db"))?;
        install_row_census(&conn)?;
        let db = Arc::new(DbMutex::new(conn));
        {
            let mut backup = ctx.backup().lock();
            backup.set_storage_dir_for_harness(storage.clone(), Harness::Opencode);
            backup.set_db_harness(Harness::Opencode);
            backup.set_db_project_key(SESSION.to_owned());
            backup.set_db_pool(db.clone());
        }
        ctx.set_db(db.clone());
        Ok(Self {
            ctx,
            db,
            project,
            storage,
            enabled,
        })
    }

    fn apply_setting(&self, user: &Path) -> Result<u64> {
        let boundary = self.storage.join(BOUNDARY);
        let before = file_len(&boundary)?;
        aft::config_live::reload_file_history(&self.ctx, Some(user.to_path_buf()));
        let state = self.ctx.admit_local_history(Some(&Harness::Opencode));
        if self.enabled {
            state.require_generation()?;
        } else {
            ensure(
                matches!(
                    state.require_generation(),
                    Err(aft::error::AftError::BackupsDisabled)
                ),
                "the approved off setting was not applied",
            )?;
        }
        let after = file_len(&boundary)?;
        ensure(after <= 4096, "boundary record exceeds 4 KiB")?;
        ensure(
            self.enabled || after > 0,
            "off startup did not persist its boundary",
        )?;
        // A fresh off store records the disabled state at startup, not during an edit.
        Ok(if before == 0 { after } else { 0 })
    }

    fn call(&self, name: &str, params: Value, handler: Handler) -> Result<Value> {
        let req = RawRequest {
            id: format!("workload-{name}"),
            command: name.to_owned(),
            params,
            lsp_hints: None,
            session_id: Some(SESSION.to_owned()),
        };
        let state = self.ctx.admit_local_history(Some(&Harness::Opencode));
        let response = with_history_admission(state, || {
            let _finish = aft::run_tool_call::FinishUndoSteps(&self.ctx);
            handler(&req, &self.ctx)
        });
        let data = response.data;
        ensure(
            response.success
                && data["complete"] != false
                && data["no_op"] != true
                && (!self.enabled || data["backup_skipped_reason"].is_null()),
            format!("{name} did not complete without a history skip: {data}"),
        )?;
        Ok(data)
    }

    fn written_bytes(&self) -> Result<u64> {
        let conn = self
            .db
            .lock()
            .map_err(|_| io::Error::other("DB lock poisoned"))?;
        // Include counters already folded into minute rows at both endpoints.
        // A time window can contain writes from more than one trial.
        let ledger = write_ledger::census(&conn, 0, None, i64::MAX as u64)?;
        let disk = ledger
            .writers
            .iter()
            .filter(|row| {
                [Domain::Backups, Domain::Checkpoints]
                    .iter()
                    .any(|domain| row.domain == domain.as_str())
            })
            .map(|row| row.logical_bytes)
            .sum::<u64>();
        Ok(disk + row_writes(&conn)?)
    }

    fn retained_bytes(&self) -> Result<u64> {
        let mut disk = 0;
        for dir in [
            self.storage.clone(),
            self.storage.join("opencode"),
            self.storage.join("unbound"),
        ] {
            disk += tree_bytes(&dir.join("backups"))?;
            disk += tree_bytes(&dir.join("checkpoints"))?;
        }
        let conn = self
            .db
            .lock()
            .map_err(|_| io::Error::other("DB lock poisoned"))?;
        Ok(disk + retained_rows(&conn)?)
    }
}

fn run_batch(root: &Path, enabled: bool, reopened: bool) -> Result<bool> {
    let workload = Workload::new(root, enabled)?;
    let user = root.join("settings.json");
    fs::write(&user, json!({"backup": {"enabled": enabled}}).to_string())?;
    let boundary_written = workload.apply_setting(&user)?;
    let mut valid = true;
    for run in 0..RUNS {
        let number = run + if reopened { RUNS } else { 0 };
        let mut report = json!({
            "system": format!("{}-{}", std::env::consts::OS, std::env::consts::ARCH),
            "state": if enabled { "on" } else { "off" },
            "store_age": if reopened { "reopened" } else { "fresh" },
            "run": number + 1,
        });
        let result = run_trial(
            &workload,
            number,
            if run == 0 { boundary_written } else { 0 },
            &mut report,
        );
        report["valid"] = json!(result.is_ok());
        if let Err(error) = result {
            report["error"] = json!(error.to_string());
            valid = false;
        }
        println!("{report}");
    }
    Ok(valid)
}

fn run_trial(
    workload: &Workload,
    number: usize,
    boundary_written: u64,
    report: &mut Value,
) -> Result<()> {
    let dir = workload.project.join(format!("trial-{number}"));
    let tree = dir.join("tree");
    fs::create_dir_all(&tree)?;
    for i in 0..TREE_FILES {
        fs::write(tree.join(format!("file-{i}.txt")), fixture_text(4096))?;
    }
    let before = workload.written_bytes()?;
    let start = Instant::now();
    let mutations = mutate(workload, &dir);
    report["elapsed_ms"] = json!(start.elapsed().as_secs_f64() * 1_000.0);
    let written = workload
        .written_bytes()?
        .checked_sub(before)
        .ok_or_else(|| io::Error::other("history write census went backwards"))?;
    let retained = workload.retained_bytes()?;
    let boundary = file_len(&workload.storage.join(BOUNDARY))?;
    ensure(boundary <= 4096, "boundary record exceeds 4 KiB")?;
    report["history_bytes_written"] = json!(written + boundary_written);
    report["retained_history_bytes"] = json!(retained + boundary);
    mutations?;
    verify_mutations(&dir)?;
    if workload.enabled {
        ensure(
            written > 0 && retained > 0,
            "on trial recorded no history bytes",
        )?;
        let file = dir.join("large.txt");
        workload.call(
            "undo",
            json!({"file": file}),
            aft::commands::undo::handle_undo,
        )?;
        ensure(
            fs::read_to_string(file)? == fixture_text(1 << 20),
            "undo did not restore the pre-edit content",
        )?;
    } else {
        ensure(
            written == 0 && retained == 0,
            "off trial wrote or retained history other than the boundary",
        )?;
    }
    Ok(())
}

fn fixture_text(size: usize) -> String {
    let mut text = "original\n".to_owned();
    let filler = "abcdefghijklmnopqrstuvwxyz12345\n";
    let remaining = size - text.len();
    text.push_str(&filler.repeat(remaining / filler.len()));
    text.push_str(&filler[..remaining % filler.len()]);
    text
}

fn mutate(workload: &Workload, dir: &Path) -> Result<()> {
    use aft::commands::{apply_patch, delete_file, edit_match, move_file, write};

    for (name, size) in files() {
        let file = dir.join(name);
        let created = workload.call(
            "write",
            json!({"file": file, "content": fixture_text(size)}),
            write::handle_write,
        )?;
        ensure(created["created"] == true, "write did not create its file")?;
        let edited = workload.call(
            "edit_match",
            json!({"file": file, "match": "original", "replacement": "modified"}),
            edit_match::handle_edit_match,
        )?;
        ensure(
            edited["replacements"] == 1 && (!workload.enabled || edited["backup_id"].is_string()),
            format!("edit did not replace its target or save its undo step: {edited}"),
        )?;
    }
    let mut patch = "*** Begin Patch\n".to_owned();
    for index in 0..PATCH_FILES {
        writeln!(
            patch,
            "*** Update File: {}\n@@\n-modified\n+patched!",
            dir.join(format!("small-{index}.txt")).display()
        )?;
    }
    patch.push_str("*** End Patch\n");
    workload.call(
        "apply_patch",
        json!({"patch_text": patch}),
        apply_patch::handle_apply_patch,
    )?;
    let moved = workload.call(
        "move_file",
        json!({"file": dir.join("small-0.txt"), "destination": dir.join("renamed.txt")}),
        move_file::handle_move_file,
    )?;
    ensure(
        moved["moved"] == true && (!workload.enabled || moved["backup_id"].is_string()),
        format!("rename did not move its file or save its undo step: {moved}"),
    )?;
    let deleted = workload.call(
        "delete_file",
        json!({"file": dir.join("tree"), "recursive": true}),
        delete_file::handle_delete_file,
    )?;
    // The folder itself has an undo step, too.
    ensure(
        deleted["files_deleted"] == TREE_FILES
            && (!workload.enabled
                || deleted["backup_ids"]
                    .as_array()
                    .is_some_and(|ids| ids.len() == TREE_FILES + 1)),
        format!(
            "recursive delete did not remove all files or save all of their undo steps: {deleted}"
        ),
    )
}

fn files() -> impl Iterator<Item = (String, usize)> {
    (0..SMALL_FILES)
        .map(|index| (format!("small-{index}.txt"), 4096))
        .chain(std::iter::once(("large.txt".to_owned(), 1 << 20)))
}

fn verify_mutations(dir: &Path) -> Result<()> {
    for (index, (name, size)) in files().enumerate() {
        let path = dir.join(if index == 0 { "renamed.txt" } else { &name });
        let expected = if index < PATCH_FILES {
            "patched!"
        } else {
            "modified"
        };
        ensure(
            fs::read_to_string(&path)? == fixture_text(size).replacen("original", expected, 1),
            format!("incorrect final content for {}", path.display()),
        )?;
    }
    ensure(
        !dir.join("small-0.txt").try_exists()? && !dir.join("tree").try_exists()?,
        "rename source or deleted tree is still present",
    )
}

fn file_len(path: &Path) -> io::Result<u64> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.is_file() => Ok(meta.len()),
        Ok(_) => Err(io::Error::other(format!(
            "expected a regular file: {}",
            path.display()
        ))),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(0),
        Err(error) => Err(error),
    }
}

fn tree_bytes(path: &Path) -> io::Result<u64> {
    let meta = match fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(0),
        Err(error) => return Err(error),
    };
    if meta.is_dir() {
        fs::read_dir(path)?.try_fold(0, |total, entry| Ok(total + tree_bytes(&entry?.path())?))
    } else if meta.is_file() {
        Ok(meta.len())
    } else {
        Err(io::Error::other(format!(
            "unexpected history entry: {}",
            path.display()
        )))
    }
}

fn payload_bytes(alias: &str) -> String {
    // Count the supplied text and blob bytes plus the timestamp and boolean
    // as logical values, not the rowid, index entries or SQLite page overhead.
    let columns = [
        "backup_id",
        "harness",
        "session_id",
        "project_key",
        "op_id",
        "order_blob",
        "file_path",
        "path_hash",
        "backup_path",
        "kind",
        "description",
        "restore_meta",
    ];
    let mut expression = "(8 + 1".to_owned();
    for column in columns {
        expression.push_str(&format!(
            " + COALESCE(length(CAST({alias}.{column} AS BLOB)), 0)"
        ));
    }
    expression.push(')');
    expression
}

fn install_row_census(conn: &rusqlite::Connection) -> rusqlite::Result<()> {
    // A row can be rewritten or evicted in the same trial. Count committed
    // writes on the workload connection rather than changes in retained size.
    let bytes = payload_bytes("new");
    conn.execute_batch(&format!(
        "PRAGMA temp_store = MEMORY;
         CREATE TEMP TABLE history_writes(bytes INTEGER NOT NULL);
         INSERT INTO history_writes VALUES (0);
         CREATE TEMP TRIGGER count_history_insert AFTER INSERT ON main.backups BEGIN
             UPDATE history_writes SET bytes = bytes + {bytes};
         END;
         CREATE TEMP TRIGGER count_history_update AFTER UPDATE ON main.backups BEGIN
             UPDATE history_writes SET bytes = bytes + {bytes};
         END;"
    ))
}

fn row_writes(conn: &rusqlite::Connection) -> rusqlite::Result<u64> {
    conn.query_row("SELECT bytes FROM temp.history_writes", [], |row| {
        read_u64(row, 0)
    })
}

fn retained_rows(conn: &rusqlite::Connection) -> rusqlite::Result<u64> {
    conn.query_row(
        &format!(
            "SELECT COALESCE(SUM({}), 0) FROM main.backups AS b",
            payload_bytes("b")
        ),
        [],
        |row| read_u64(row, 0),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn row_census_counts_committed_rewrites_separately_from_retained_bytes() -> Result<()> {
        let fixture = tempfile::tempdir()?;
        let path = fixture.path().join("aft.db");
        let conn = db::open(&path)?;
        install_row_census(&conn)?;
        conn.execute_batch(
            "INSERT INTO backups (backup_id, harness, session_id, project_key, order_blob,
                                   file_path, path_hash, kind, created_at)
             VALUES ('id', 'pi', 's', 'p', zeroblob(16), 'β', 'h', 'content', 1);
             UPDATE backups SET restore_meta = '{}';
             BEGIN;
             UPDATE backups SET restore_meta = 'rolled back';
             ROLLBACK;",
        )?;
        assert_eq!(row_writes(&conn)?, 41 + 43);
        assert_eq!(retained_rows(&conn)?, 43);
        drop(conn);

        let reopened = db::open(&path)?;
        install_row_census(&reopened)?;
        assert_eq!(row_writes(&reopened)?, 0);
        assert_eq!(retained_rows(&reopened)?, 43);
        Ok(())
    }
}
