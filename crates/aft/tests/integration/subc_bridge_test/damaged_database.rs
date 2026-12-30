use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::Duration;

use serde_json::{json, Value};
use subc_protocol::session::ModuleControlRequest;
use subc_protocol::{Frame, FrameType, PROTOCOL_VERSION};
use subc_transport::connection_file::{self, ConnectionInfo, Endpoint, SCHEMA_VERSION};
use tokio::net::{TcpListener, TcpStream};

use crate::test_helpers::{aft_binary::aft_binary, AftProcess};

use super::super::{
    read_any_frame_timeout, send_control_request, send_registered_tool_call, send_route_bind,
    tool_result_body, FAKE_DAEMON_VERSION,
};
use super::{accept_fake_module, ack_catalog_update};

const DEADLINE: Duration = Duration::from_secs(30);

const SUMMARY: &str = "Agent Foundational Toolkit's database is damaged, so it can't edit files or run commands. Run `ck doctor`.";
const REFUSAL: &str = "Agent Foundational Toolkit's database is damaged, so it can't edit files or run commands. Reading and searching still work. Run `ck doctor`.";

#[derive(Clone, Copy, Debug)]
enum Damage {
    /// Rubbish instead of the first 100 bytes.
    Header,
    /// Rubbish instead of the root page of this table or index.
    Page(&'static str),
    Empty,
    /// Only the first half of the file is left.
    Truncated,
}

struct Fixture {
    home: tempfile::TempDir,
    root: PathBuf,
    storage: PathBuf,
    db: PathBuf,
}

impl Fixture {
    fn new(damage: Damage) -> Self {
        let home = tempfile::tempdir().unwrap();
        let root = home.path().join("project");
        let storage = home.path().join("storage");
        for dir in [&root, &storage] {
            fs::create_dir(dir).unwrap();
        }
        fs::write(root.join("probe.txt"), "alpha\nbeta\n").unwrap();
        let db = storage.join("aft.db");
        seed_database(&db, damage);
        Self {
            home,
            root,
            storage,
            db,
        }
    }

    fn checksum(&self) -> String {
        blake3::hash(&fs::read(&self.db).unwrap())
            .to_hex()
            .to_string()
    }

    fn files(&self) -> Vec<String> {
        let mut files: Vec<_> = fs::read_dir(&self.storage)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .filter(|name| name.starts_with("aft.db"))
            .collect();
        files.sort();
        files
    }
}

fn seed_database(path: &Path, damage: Damage) {
    if matches!(damage, Damage::Empty) {
        fs::write(path, []).unwrap();
        return;
    }
    let conn = aft::db::open(path).unwrap();
    let page_size: i64 = conn
        .pragma_query_value(None, "page_size", |r| r.get(0))
        .unwrap();
    let object = match damage {
        Damage::Page(object) => object,
        _ => "bash_tasks",
    };
    let page: i64 = conn
        .query_row(
            "SELECT rootpage FROM sqlite_schema WHERE name = ?1",
            [object],
            |r| r.get(0),
        )
        .unwrap();
    drop(conn);
    let (page, page_size) = (page as usize, page_size as usize);
    let mut bytes = fs::read(path).unwrap();
    assert!(bytes.starts_with(b"SQLite format 3\0"));
    match damage {
        Damage::Header => bytes[..100].fill(0xa7),
        Damage::Page(_) => {
            assert!(page > 1 && page * page_size < bytes.len());
            bytes[(page - 1) * page_size..page * page_size].fill(0xa7);
        }
        Damage::Truncated => bytes.truncate(bytes.len() / 2),
        Damage::Empty => unreachable!(),
    }
    fs::write(path, bytes).unwrap();
}

struct Module(Child);

impl Drop for Module {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

async fn spawn_module(
    fixture: &Fixture,
) -> (
    Module,
    TcpListener,
    Vec<u8>,
    [u8; subc_transport::DAEMON_ID_LEN],
) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let key = vec![0x42; subc_transport::KEY_LEN];
    let daemon_id = [0x24; subc_transport::DAEMON_ID_LEN];
    let path = fixture.home.path().join("connection.json");
    connection_file::write_atomic(
        &path,
        &ConnectionInfo {
            schema: SCHEMA_VERSION,
            wire_version: Some(PROTOCOL_VERSION),
            endpoints: vec![Endpoint {
                host: "127.0.0.1".into(),
                port: listener.local_addr().unwrap().port(),
            }],
            key: key.clone(),
            daemon_id,
            pid: std::process::id(),
            daemon_ver: FAKE_DAEMON_VERSION.into(),
        },
    )
    .unwrap();
    let module = Command::new(aft_binary())
        .arg("--subc")
        .arg(path)
        .current_dir(&fixture.root)
        .env_remove("SUBC_MODULE_ID")
        .env_remove("SUBC_LAUNCH_NONCE")
        .env("HOME", fixture.home.path())
        .env("USERPROFILE", fixture.home.path())
        .env("XDG_CONFIG_HOME", fixture.home.path().join("config"))
        .env("XDG_DATA_HOME", fixture.home.path().join("data"))
        .env("AFT_CACHE_DIR", fixture.home.path().join("cache"))
        .env("AFT_STORAGE_DIR", &fixture.storage)
        .env("AFT_TEST_DISABLE_FILE_WATCHER", "1")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(fs::File::create(fixture.home.path().join("module.log")).unwrap())
        .spawn()
        .unwrap();
    (Module(module), listener, key, daemon_id)
}

async fn reply(stream: &mut TcpStream, corr: u64, ready: &mut Option<bool>) -> Frame {
    loop {
        let frame = read_any_frame_timeout(stream, "damaged database reply").await;
        if frame.header.ty == FrameType::Request && frame.header.channel == 0 {
            let body: Value = serde_json::from_slice(&frame.body).unwrap();
            assert_eq!(body["op"], "catalog.update");
            *ready = body["ready"].as_bool();
            ack_catalog_update(stream, frame.header.corr).await;
        } else if frame.header.corr == corr
            && matches!(frame.header.ty, FrameType::Response | FrameType::Error)
        {
            return frame;
        }
    }
}

async fn health(stream: &mut TcpStream, corr: u64, ready: &mut Option<bool>) -> Value {
    send_control_request(stream, corr, ModuleControlRequest::HealthCheck {}).await;
    let frame = reply(stream, corr, ready).await;
    let mut body: Value = serde_json::from_slice(&frame.body).unwrap();
    body.as_object_mut().unwrap().remove("metrics");
    body
}

fn arguments(tool: &str, fixture: &Fixture) -> Value {
    let probe = fixture.root.join("probe.txt");
    match tool {
        "read" => json!({ "path": probe }),
        "grep" => json!({ "pattern": "alpha" }),
        "edit" => {
            json!({ "path": probe, "edits": [{ "oldString": "beta", "newString": "gamma" }] })
        }
        "bash" => json!({ "command": "echo ran > ran.txt", "description": "Writing a marker" }),
        "bash_status" => json!({ "taskId": "bash-0000000000000001" }),
        "safety" => json!({ "op": "undo", "path": probe }),
        other => unreachable!("{other}"),
    }
}

/// The shipped program behind a stand-in daemon, with one project bound.
struct Session {
    module: Module,
    stream: TcpStream,
    ready: Option<bool>,
    corr: u64,
}

impl Session {
    async fn start(fixture: &Fixture) -> Self {
        let (module, listener, key, daemon_id) = spawn_module(fixture).await;
        let (stream, hello) = tokio::time::timeout(
            DEADLINE,
            accept_fake_module(
                &listener,
                &key,
                &daemon_id,
                &["scope.describe", "catalog.update"],
                &[],
            ),
        )
        .await
        .expect("the module registers");
        Self {
            module,
            stream,
            ready: hello.manifest.ready,
            corr: 10,
        }
    }

    async fn health(&mut self) -> Value {
        self.corr += 1;
        health(&mut self.stream, self.corr, &mut self.ready).await
    }

    /// Ask until the answer says `failing`. The database is opened beside the
    /// connection, so the first answer can come before that.
    async fn failing_health(&mut self, fixture: &Fixture) {
        let started = std::time::Instant::now();
        let health = loop {
            let health = self.health().await;
            if health["status"] == "failing" {
                break health;
            }
            assert!(started.elapsed() < DEADLINE, "{health}");
            tokio::time::sleep(Duration::from_millis(50)).await;
        };
        assert_eq!(health["summary"], SUMMARY);
        assert_eq!(health["causes"][0]["code"], "database_damaged");
        let detail = health["detail"].as_str().unwrap();
        assert!(detail.contains(fixture.db.to_str().unwrap()), "{detail}");
    }

    async fn bind(&mut self, fixture: &Fixture) {
        self.corr += 1;
        send_route_bind(&mut self.stream, 1, self.corr, &fixture.root).await;
        let frame = reply(&mut self.stream, self.corr, &mut self.ready).await;
        assert_eq!(frame.header.ty, FrameType::Response);
    }

    async fn call(&mut self, tool: &str, fixture: &Fixture) -> Value {
        self.corr += 1;
        let arguments = arguments(tool, fixture);
        send_registered_tool_call(&mut self.stream, 1, self.corr, tool, arguments, true).await;
        let frame = reply(&mut self.stream, self.corr, &mut self.ready).await;
        tool_result_body(&frame)["structuredContent"].clone()
    }
}

fn assert_refused(answer: &Value) {
    assert_eq!(answer["success"], false, "{answer}");
    assert_eq!(answer["code"], "database_unavailable", "{answer}");
    assert_eq!(answer["message"], REFUSAL, "{answer}");
}

/// The damage is logged once, and nothing else repeats SQLite's words.
fn assert_logged_once(fixture: &Fixture) {
    let log = fs::read_to_string(fixture.home.path().join("module.log")).unwrap();
    let lines: Vec<_> = log
        .lines()
        .filter(|line| {
            ["database is damaged", "malformed", "not a database"]
                .iter()
                .any(|words| line.contains(words))
        })
        .collect();
    assert_eq!(lines.len(), 1, "{lines:#?}");
}

fn runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap()
}

async fn damaged_at_the_start(damage: Damage) {
    let fixture = Fixture::new(damage);
    let before = fixture.checksum();
    let mut session = Session::start(&fixture).await;
    session.failing_health(&fixture).await;
    session.bind(&fixture).await;
    assert_eq!(session.ready, Some(true), "reading needs routes");
    for tool in ["read", "grep"] {
        let answer = session.call(tool, &fixture).await;
        assert_eq!(answer["success"], true, "{tool}: {answer}");
    }
    for tool in ["edit", "bash", "safety", "bash", "edit"] {
        assert_refused(&session.call(tool, &fixture).await);
    }
    let status = session.call("bash_status", &fixture).await;
    assert_eq!(status["code"], "database_unavailable", "{status}");
    assert!(status["message"].as_str().unwrap().ends_with(REFUSAL));
    session.failing_health(&fixture).await;

    assert!(session.module.0.try_wait().unwrap().is_none());
    assert_eq!(fixture.checksum(), before);
    let probe = fs::read_to_string(fixture.root.join("probe.txt")).unwrap();
    assert_eq!(probe, "alpha\nbeta\n");
    assert!(!fixture.root.join("ran.txt").exists());
    assert_logged_once(&fixture);
    drop(session);
    assert_eq!(fixture.checksum(), before);
    for name in fixture.files() {
        assert!(
            ["aft.db", "aft.db-wal", "aft.db-shm"].contains(&name.as_str()),
            "{name}"
        );
    }
}

#[test]
fn damaged_database_header_keeps_the_module_reading() {
    runtime().block_on(damaged_at_the_start(Damage::Header));
}

#[test]
fn damaged_database_page_met_at_the_start_keeps_the_module_reading() {
    runtime().block_on(damaged_at_the_start(Damage::Page("host_state")));
}

#[test]
fn damaged_database_cut_in_half_keeps_the_module_reading() {
    runtime().block_on(damaged_at_the_start(Damage::Truncated));
}

#[test]
fn damaged_database_check_takes_an_empty_file_as_a_new_database() {
    runtime().block_on(async {
        let fixture = Fixture::new(Damage::Empty);
        let mut session = Session::start(&fixture).await;
        session.bind(&fixture).await;
        for tool in ["edit", "bash"] {
            let answer = session.call(tool, &fixture).await;
            assert_eq!(answer["success"], true, "{tool}: {answer}");
        }
        assert_ne!(session.health().await["status"], "failing");
    });
}

/// Nothing at the start reads this index, so the first command finds the damage
/// while it writes its record, before its process exists.
#[test]
fn damaged_database_page_met_late_refuses_the_command_that_met_it() {
    runtime().block_on(async {
        let fixture = Fixture::new(Damage::Page("idx_bash_tasks_status"));
        let before = fixture.checksum();
        let mut session = Session::start(&fixture).await;
        session.bind(&fixture).await;
        let read = session.call("read", &fixture).await;
        assert_eq!(read["success"], true, "{read}");
        assert_ne!(session.health().await["status"], "failing");

        for _ in 0..3 {
            assert_refused(&session.call("bash", &fixture).await);
        }
        assert_refused(&session.call("edit", &fixture).await);
        session.failing_health(&fixture).await;
        let read = session.call("read", &fixture).await;
        assert_eq!(read["success"], true, "{read}");
        assert!(!fixture.root.join("ran.txt").exists());
        assert_logged_once(&fixture);
        drop(session);
        assert_eq!(fixture.checksum(), before);
    });
}

fn standalone(fixture: &Fixture) -> AftProcess {
    let mut aft = AftProcess::spawn_with_env(&[
        ("AFT_STORAGE_DIR", fixture.storage.as_os_str()),
        (
            "AFT_CACHE_DIR",
            fixture.home.path().join("cache").as_os_str(),
        ),
    ]);
    assert_eq!(aft.configure(&fixture.root)["success"], true);
    aft
}

fn edit_request(fixture: &Fixture) -> String {
    let probe = fixture.root.join("probe.txt");
    json!({"id": "edit", "command": "edit_match", "file": probe, "match": "beta", "replacement": "gamma"})
        .to_string()
}

#[test]
fn damaged_database_is_refused_in_standalone_mode() {
    for damage in [Damage::Header, Damage::Truncated, Damage::Page("backups")] {
        let fixture = Fixture::new(damage);
        let before = fixture.checksum();
        let mut aft = standalone(&fixture);
        let probe = fixture.root.join("probe.txt");
        let read = json!({"id": "read", "command": "read", "file": probe}).to_string();
        assert_eq!(aft.send(&read)["success"], true);
        // With the damaged `backups` table the edit itself finds the damage,
        // while it saves the copy for undo and before it writes the file.
        assert_refused(&aft.send(&edit_request(&fixture)));
        assert_refused(
            &aft.send(
                r#"{"id":"bash","command":"bash","params":{"command":"echo ran > ran.txt"}}"#,
            ),
        );
        assert_refused(
            &aft.send(&json!({"id": "undo", "command": "undo", "file": probe}).to_string()),
        );
        assert_eq!(aft.send(&read)["success"], true);
        assert!(aft.shutdown().success());
        assert_eq!(
            fs::read_to_string(&probe).unwrap(),
            "alpha\nbeta\n",
            "{damage:?}"
        );
        assert!(!fixture.root.join("ran.txt").exists());
        assert_eq!(fixture.checksum(), before, "{damage:?}");
    }
}

/// What the doctor promises for this step: the copies for undo and the finished
/// commands are files of their own.
#[test]
fn damaged_database_set_aside_keeps_undo_and_finished_commands() {
    let fixture = Fixture::new(Damage::Empty);
    let mut aft = standalone(&fixture);
    assert_eq!(aft.send(&edit_request(&fixture))["success"], true);
    let task = aft
        .send(r#"{"id":"bash","command":"bash","params":{"command":"echo ran > ran.txt"}}"#)
        ["task_id"]
        .clone();
    let status =
        json!({"id": "s", "command": "bash_status", "params": {"task_id": task}}).to_string();
    let started = std::time::Instant::now();
    while aft.send(&status)["status"] != "completed" {
        assert!(started.elapsed() < DEADLINE);
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(aft.shutdown().success());
    for name in fixture.files() {
        let aside = fixture.storage.join(format!("{name}.damaged"));
        fs::rename(fixture.storage.join(&name), aside).unwrap();
    }

    let mut aft = standalone(&fixture);
    let finished = aft.send(&status);
    assert_eq!(finished["status"], "completed", "{finished}");
    let probe = fixture.root.join("probe.txt");
    let undone = aft.send(&json!({"id": "undo", "command": "undo", "file": probe}).to_string());
    assert_eq!(undone["success"], true, "{undone}");
    assert_eq!(fs::read_to_string(&probe).unwrap(), "alpha\nbeta\n");
    assert!(aft.shutdown().success());
}

/// The answer `ck doctor` gets from the module.
#[test]
fn damaged_database_is_named_by_the_module_doctor() {
    let home = tempfile::tempdir().unwrap();
    let data = home.path().join("data");
    let storage = data.join("cortexkit").join("aft");
    fs::create_dir_all(&storage).unwrap();
    let database = storage.join("aft.db");
    seed_database(&database, Damage::Page("idx_bash_tasks_status"));
    let before = fs::read(&database).unwrap();
    let output = Command::new(aft_binary())
        .args(["doctor", "check", "--json"])
        .env("XDG_DATA_HOME", &data)
        .env("XDG_CONFIG_HOME", home.path().join("config"))
        .env("HOME", home.path())
        .env("CORTEXKIT_DOCTOR_READS", "finding-extras/v1,causes/v1")
        .stdin(Stdio::null())
        .output()
        .unwrap();
    let answer: Value = serde_json::from_slice(&output.stdout).unwrap();
    let found = answer["findings"]
        .as_array()
        .unwrap()
        .iter()
        .find(|finding| finding["id"] == "store.damaged")
        .unwrap_or_else(|| panic!("{answer:#}"));
    assert_eq!(found["severity"], "error");
    let detail = found["detail"].as_str().unwrap();
    assert!(detail.contains(database.to_str().unwrap()), "{detail}");
    assert!(detail.contains("Nothing was changed."), "{detail}");
    assert_eq!(fs::read(&database).unwrap(), before);
}
