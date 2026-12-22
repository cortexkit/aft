//! `ck upgrade --undo` puts back the older program and its copy of `aft.db`.
//! Undo histories and saved commands stay as the newer program left them, so
//! the restored rows are older than those files. The older program must start
//! and work in that state.

#![cfg(unix)]

use std::fs;
use std::path::{Path, PathBuf};

use aft::persisted_format::PersistedStore;
use serde_json::{json, Value};

use super::helpers::{user_config, wait_for_task_metadata, AftProcess};

const SESSION: &str = "upgrade-undo-session";

struct Fixture {
    dir: tempfile::TempDir,
}

impl Fixture {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir(dir.path().join("storage")).unwrap();
        fs::create_dir(dir.path().join("project")).unwrap();
        Self { dir }
    }

    fn storage(&self) -> PathBuf {
        self.dir.path().join("storage")
    }

    fn database(&self) -> PathBuf {
        self.storage().join("aft.db")
    }

    fn file(&self, name: &str) -> PathBuf {
        self.dir.path().join("project").join(name)
    }

    fn text(&self, name: &str) -> String {
        fs::read_to_string(self.file(name)).unwrap()
    }

    fn start(&self) -> Program<'_> {
        let mut aft = AftProcess::spawn();
        let response = aft.send(
            &json!({
                "id": "configure",
                "session_id": SESSION,
                "command": "configure",
                "harness": "opencode",
                "project_root": self.dir.path().join("project"),
                "storage_dir": self.storage(),
                "config": user_config(json!({
                    "bash": { "rewrite": false, "compress": false, "background": true }
                })),
            })
            .to_string(),
        );
        assert_eq!(response["success"], true, "configure: {response:?}");
        Program { aft, fixture: self }
    }

    fn floor(&self) -> u64 {
        aft::reader_floor::read(&self.storage())
            .unwrap()
            .unwrap()
            .get(PersistedStore::AftDb)
            .unwrap()
    }
}

struct Program<'a> {
    aft: AftProcess,
    fixture: &'a Fixture,
}

impl Program<'_> {
    fn send(&mut self, mut request: Value) -> Value {
        request["id"] = json!("request");
        request["session_id"] = json!(SESSION);
        self.aft.send(&request.to_string())
    }

    fn ok(&mut self, request: Value) -> Value {
        let response = self.send(request.clone());
        assert_eq!(response["success"], true, "{request}: {response}");
        response
    }

    fn write(&mut self, name: &str, content: &str) {
        let file = self.fixture.file(name);
        self.ok(json!({"command": "write", "file": file, "content": content}));
    }

    fn undo(&mut self, name: &str) {
        let file = self.fixture.file(name);
        self.ok(json!({"command": "undo", "file": file}));
    }

    /// Run a command in the background until its end is saved.
    fn run(&mut self, command: &str) -> String {
        let response = self.ok(json!({
            "command": "bash",
            "params": { "command": command, "background": true },
        }));
        let task = response["task_id"].as_str().unwrap().to_string();
        wait_for_task_metadata(&self.fixture.storage(), "opencode", &task, "completed");
        task
    }

    fn task_status(&mut self, task: &str) -> Value {
        self.send(json!({"command": "bash_status", "params": { "task_id": task }}))
    }

    fn stop(self) {
        assert!(self.aft.shutdown().success());
    }
}

/// Every row that names an undo step or a saved command.
fn rows(database: &Path) -> (i64, i64) {
    let conn = aft::db::open_readonly(database).unwrap();
    let count = |table: &str| {
        conn.query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |row| {
            row.get(0)
        })
        .unwrap()
    };
    (count("backups"), count("bash_tasks"))
}

#[test]
fn the_older_program_works_with_its_restored_database_and_newer_files() {
    let fixture = Fixture::new();
    let supported = u64::from(PersistedStore::AftDb.supported());

    let mut older = fixture.start();
    older.write("kept.txt", "kept 1\n");
    older.write("kept.txt", "kept 2\n");
    older.write("shared.txt", "shared 1\n");
    older.write("shared.txt", "shared 2\n");
    let old_task = older.run("echo from-the-older-program");
    older.stop();
    let copy = fixture.dir.path().join("aft.db.copy");
    {
        let conn = aft::db::open_readonly(&fixture.database()).unwrap();
        conn.execute("VACUUM INTO ?1", [copy.to_str().unwrap()])
            .unwrap();
    }

    // The newer program: more undo steps and commands, then the marks it
    // leaves in the database and in its floor.
    let mut newer = fixture.start();
    newer.write("shared.txt", "shared 3\n");
    newer.write("new.txt", "new 1\n");
    newer.write("new.txt", "new 2\n");
    let newer_task = newer.run("echo from-the-newer-program");
    newer.stop();
    aft::reader_floor::raise(
        &fixture.storage(),
        &[(PersistedStore::AftDb, supported as u32 + 1)],
    )
    .unwrap();
    {
        let conn = aft::db::open(&fixture.database()).unwrap();
        conn.execute("UPDATE schema_version SET version = version + 1", [])
            .unwrap();
    }
    assert!(rows(&copy).0 < rows(&fixture.database()).0);
    assert!(rows(&copy).1 < rows(&fixture.database()).1);
    let format_floor = aft::reader_floor::format_floor_path(&fixture.storage());
    let floors = fs::read(&format_floor).unwrap();

    // The undo.
    for suffix in ["", "-wal", "-shm"] {
        let _ = fs::remove_file(format!("{}{suffix}", fixture.database().display()));
    }
    fs::copy(&copy, fixture.database()).unwrap();
    assert_eq!(fixture.floor(), supported + 1);

    let mut older = fixture.start();
    assert_eq!(fixture.floor(), supported);
    assert_eq!(fs::read(&format_floor).unwrap(), floors);
    let status = older.ok(json!({"command": "status"}));
    assert!(
        !status.to_string().contains(aft::persisted_format::CODE),
        "{status}"
    );

    // A step whose row is in the copy.
    older.undo("kept.txt");
    assert_eq!(fixture.text("kept.txt"), "kept 1\n");
    // A file with one step the copy knows and one it doesn't: the newest
    // step comes first, and the older one is still reachable behind it.
    older.undo("shared.txt");
    assert_eq!(fixture.text("shared.txt"), "shared 2\n");
    older.undo("shared.txt");
    assert_eq!(fixture.text("shared.txt"), "shared 1\n");
    // A file whose steps have no row at all.
    older.undo("new.txt");
    assert_eq!(fixture.text("new.txt"), "new 1\n");

    for (task, output) in [
        (&old_task, "from-the-older-program"),
        (&newer_task, "from-the-newer-program"),
    ] {
        let status = older.task_status(task);
        assert_eq!(status["success"], true, "{task}: {status}");
        assert!(status.to_string().contains(output), "{task}: {status}");
    }

    let before = rows(&fixture.database());
    let task = older.run("echo after-the-undo");
    assert!(older
        .task_status(&task)
        .to_string()
        .contains("after-the-undo"));
    older.write("kept.txt", "kept 3\n");
    assert_eq!(fixture.text("kept.txt"), "kept 3\n");
    let after = rows(&fixture.database());
    assert!(
        after.0 > before.0 && after.1 > before.1,
        "new work must reach the restored database: {before:?} -> {after:?}"
    );
    older.undo("kept.txt");
    assert_eq!(fixture.text("kept.txt"), "kept 1\n");
    older.stop();
}
