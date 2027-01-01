use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::Duration;

use serde_json::{json, Value};
use subc_protocol::session::ModuleControlRequest;
use subc_protocol::{BindIdentity, Frame, FrameType, Principal, RouteTarget, PROTOCOL_VERSION};
use subc_transport::connection_file::{self, ConnectionInfo, Endpoint, SCHEMA_VERSION};
use tokio::net::{TcpListener, TcpStream};

use crate::test_helpers::{aft_binary::aft_binary, AftProcess};

use super::super::{
    read_any_frame_timeout, send_control_request, send_registered_tool_call, tool_result_body,
    FAKE_DAEMON_VERSION,
};
use super::accept_fake_module;

const DEADLINE: Duration = Duration::from_secs(30);

const SUMMARY: &str = "Agent Foundational Toolkit's database is damaged, so it can't edit files or run commands. Run `ck doctor`.";
const REFUSAL: &str = "Agent Foundational Toolkit's database is damaged, so it can't edit files or run commands. Reading and searching still work. Run `ck doctor`.";
const PART_SUMMARY: &str = "Part of Agent Foundational Toolkit's database is damaged. Most things work, but some edits or commands may be refused. Run `ck doctor`.";
const PART_REFUSAL: &str = "Agent Foundational Toolkit's database is damaged in a part that this call needs, so the call was refused. Run `ck doctor`.";

#[derive(Clone, Copy, Debug)]
enum Damage {
    /// Rubbish instead of the first 100 bytes.
    Header,
    /// Rubbish instead of the root page of this table or index.
    Page(&'static str),
    Empty,
    OrphanedWal {
        missing: bool,
    },
    /// Only the first half of the file is left.
    Truncated,
}

struct Fixture {
    home: tempfile::TempDir,
    root: PathBuf,
    storage: PathBuf,
    db: PathBuf,
    fast_housekeeping: bool,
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
            fast_housekeeping: false,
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
    if let Damage::OrphanedWal { missing } = damage {
        if !missing {
            fs::write(path, []).unwrap();
        }
        fs::write(path.with_file_name("aft.db-wal"), b"remaining log bytes").unwrap();
        fs::write(path.with_file_name("aft.db-shm"), b"shared memory bytes").unwrap();
        return;
    }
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
        Damage::Empty | Damage::OrphanedWal { .. } => unreachable!(),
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
        .env(
            "AFT_TEST_MAINTENANCE_INTERVAL_MS",
            if fixture.fast_housekeeping {
                "200"
            } else {
                "60000"
            },
        )
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(fs::File::create(fixture.home.path().join("module.log")).unwrap())
        .spawn()
        .unwrap();
    (Module(module), listener, key, daemon_id)
}

async fn reply(stream: &mut TcpStream, corr: u64) -> Frame {
    loop {
        let frame = read_any_frame_timeout(stream, "damaged database reply").await;
        if frame.header.corr == corr
            && matches!(frame.header.ty, FrameType::Response | FrameType::Error)
        {
            return frame;
        }
    }
}

async fn health(stream: &mut TcpStream, corr: u64) -> Value {
    send_control_request(stream, corr, ModuleControlRequest::HealthCheck {}).await;
    let frame = reply(stream, corr).await;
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
    corr: u64,
}

impl Session {
    async fn start(fixture: &Fixture) -> Self {
        let (module, listener, key, daemon_id) = spawn_module(fixture).await;
        let (stream, _) = tokio::time::timeout(
            DEADLINE,
            accept_fake_module(&listener, &key, &daemon_id, &[], false),
        )
        .await
        .expect("the module registers");
        Self {
            module,
            stream,
            corr: 10,
        }
    }

    async fn health(&mut self) -> Value {
        self.corr += 1;
        health(&mut self.stream, self.corr).await
    }

    /// Ask until the answer has this summary. Other threads open and maintain the
    /// database, so the first answers can come before they meet the damage.
    async fn damage_in_health(&mut self, fixture: &Fixture, status: &str, summary: &str) {
        let started = std::time::Instant::now();
        let health = loop {
            let health = self.health().await;
            if health["summary"] == summary {
                break health;
            }
            assert!(started.elapsed() < DEADLINE, "{health}");
            tokio::time::sleep(Duration::from_millis(50)).await;
        };
        assert_eq!(health["status"], status);
        let detail = health["detail"].as_str().unwrap();
        assert_eq!(detail.matches(" is damaged (").count(), 1, "{detail}");
        // Each part of AFT names the file in the spelling it was given, and
        // Windows' temporary folder has a short and a long one.
        let shown = detail
            .split_once("atabase ")
            .and_then(|(_, rest)| rest.split_once(" is damaged ("))
            .map_or("", |(path, _)| path);
        assert!(!shown.starts_with(r"\\?\"), "{detail}");
        assert_eq!(
            fs::canonicalize(shown).ok(),
            fs::canonicalize(&fixture.db).ok(),
            "{detail}"
        );
    }

    async fn works(&mut self, tool: &str, fixture: &Fixture) {
        let answer = self.call(tool, fixture).await;
        assert_eq!(answer["success"], true, "{tool}: {answer}");
    }

    async fn bind(&mut self, fixture: &Fixture) {
        self.corr += 1;
        let mut bind = serde_json::to_value(ModuleControlRequest::RouteBind {
            route_channel: 1,
            epoch: 1,
            target: RouteTarget::ToolProvider {
                module_id: "aft".into(),
            },
            identity: BindIdentity::new("runner", "damaged-database"),
            principal: Some(Principal::Direct),
            consumer_capabilities: None,
            admission_facts: Default::default(),
            scope: Some(subc_protocol::scope::ScopeStamp::new(
                Principal::Direct,
                "damaged-database",
                1,
                subc_protocol::scope::ScopeKind::Head,
            )),
            role_versions: None,
            call_mode: None,
        })
        .unwrap();
        aft::subc::stamp_bind_workdir_for_test(&mut bind, &fixture.root);
        send_control_request(&mut self.stream, self.corr, bind).await;
        let frame = reply(&mut self.stream, self.corr).await;
        assert_eq!(
            frame.header.ty,
            FrameType::Response,
            "{}",
            String::from_utf8_lossy(&frame.body)
        );
    }

    async fn call(&mut self, tool: &str, fixture: &Fixture) -> Value {
        self.corr += 1;
        let arguments = arguments(tool, fixture);
        send_registered_tool_call(&mut self.stream, 1, self.corr, tool, arguments, true).await;
        let frame = reply(&mut self.stream, self.corr).await;
        assert_eq!(
            frame.header.ty,
            FrameType::Response,
            "{}",
            String::from_utf8_lossy(&frame.body)
        );
        tool_result_body(&frame)["structuredContent"].clone()
    }
}

fn assert_refused(answer: &Value, message: &str) {
    assert_eq!(answer["success"], false, "{answer}");
    assert_eq!(answer["code"], "database_unavailable", "{answer}");
    assert_eq!(answer["message"], message, "{answer}");
}

fn log_lines(fixture: &Fixture, words: &[&str]) -> Vec<String> {
    fs::read_to_string(fixture.home.path().join("module.log"))
        .unwrap()
        .lines()
        .filter(|line| words.iter().any(|words| line.contains(words)))
        .map(str::to_owned)
        .collect()
}

fn runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap()
}

async fn cannot_be_opened(damage: Damage) {
    let fixture = Fixture::new(damage);
    let before = fixture.checksum();
    let mut session = Session::start(&fixture).await;
    session.damage_in_health(&fixture, "failing", SUMMARY).await;
    session.bind(&fixture).await;
    for tool in ["read", "grep"] {
        session.works(tool, &fixture).await;
    }
    for tool in ["edit", "bash", "safety", "bash", "edit"] {
        assert_refused(&session.call(tool, &fixture).await, REFUSAL);
    }
    let status = session.call("bash_status", &fixture).await;
    assert_eq!(status["code"], "database_unavailable", "{status}");
    assert!(status["message"].as_str().unwrap().ends_with(REFUSAL));
    session.damage_in_health(&fixture, "failing", SUMMARY).await;

    assert!(session.module.0.try_wait().unwrap().is_none());
    let probe = fs::read_to_string(fixture.root.join("probe.txt")).unwrap();
    assert_eq!(probe, "alpha\nbeta\n");
    assert!(!fixture.root.join("ran.txt").exists());
    let lines = log_lines(&fixture, &["is damaged", "malformed", "not a database"]);
    assert_eq!(
        lines
            .iter()
            .filter(|line| line.contains("the database is damaged; edits and commands"))
            .count(),
        1,
        "{lines:#?}"
    );
    // Opening the project can also log why it could not read the recorded
    // project identity. That does not add another damage notice to health.
    assert!(
        lines.iter().all(
            |line| line.contains("the database is damaged; edits and commands")
                || line.contains("legacy pin unreadable (aft.db busy): identity provisional")
        ),
        "{lines:#?}"
    );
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
    runtime().block_on(cannot_be_opened(Damage::Header));
}

#[test]
fn damaged_database_page_that_opening_reads_keeps_the_module_reading() {
    let page = Damage::Page("sqlite_autoindex_host_state_1");
    runtime().block_on(cannot_be_opened(page));
}

#[test]
fn damaged_database_cut_in_half_keeps_the_module_reading() {
    runtime().block_on(cannot_be_opened(Damage::Truncated));
}

#[test]
fn damaged_database_orphaned_wal_stays_untouched_in_module_and_standalone() {
    for (missing, state) in [(true, "missing"), (false, "empty")] {
        let fixture = Fixture::new(Damage::OrphanedWal { missing });
        let cause = format!("aft.db is {state}, but its log aft.db-wal still holds data");
        let assert_preserved = || {
            let names = if missing {
                vec!["aft.db-shm", "aft.db-wal"]
            } else {
                vec!["aft.db", "aft.db-shm", "aft.db-wal"]
            };
            assert_eq!(fixture.files(), names);
            if !missing {
                assert_eq!(fs::read(&fixture.db).unwrap(), b"");
            }
            assert_eq!(
                fs::read(fixture.storage.join("aft.db-wal")).unwrap(),
                b"remaining log bytes"
            );
            assert_eq!(
                fs::read(fixture.storage.join("aft.db-shm")).unwrap(),
                b"shared memory bytes"
            );
        };
        runtime().block_on(async {
            let mut session = Session::start(&fixture).await;
            session.damage_in_health(&fixture, "failing", SUMMARY).await;
            let health = session.health().await;
            assert!(
                health["detail"].as_str().unwrap().contains(&cause),
                "{health}"
            );
            session.bind(&fixture).await;
            session.works("read", &fixture).await;
            assert_refused(&session.call("edit", &fixture).await, REFUSAL);
        });
        assert_preserved();

        let mut aft = standalone(&fixture);
        assert_refused(&aft.send(&edit_request(&fixture)), REFUSAL);
        assert!(aft.shutdown().success());
        assert_preserved();
    }
}

#[test]
fn damaged_database_check_takes_an_empty_file_as_a_new_database() {
    runtime().block_on(async {
        let fixture = Fixture::new(Damage::Empty);
        let mut session = Session::start(&fixture).await;
        session.bind(&fixture).await;
        for tool in ["edit", "bash"] {
            session.works(tool, &fixture).await;
        }
        let health = session.health().await;
        assert_ne!(health["summary"], SUMMARY);
        assert_ne!(health["summary"], PART_SUMMARY);
    });
}

/// Nothing at the start reads this index. A command meets the damage while it
/// writes its record, before its process exists. An edit doesn't need the index.
#[test]
fn damaged_database_page_met_late_refuses_only_the_calls_that_need_it() {
    runtime().block_on(async {
        let fixture = Fixture::new(Damage::Page("idx_bash_tasks_status"));
        let mut session = Session::start(&fixture).await;
        session.bind(&fixture).await;
        session.works("read", &fixture).await;
        let health = session.health().await;
        assert_ne!(health["summary"], PART_SUMMARY, "{health}");

        for _ in 0..3 {
            assert_refused(&session.call("bash", &fixture).await, PART_REFUSAL);
        }
        assert!(!fixture.root.join("ran.txt").exists());
        session
            .damage_in_health(&fixture, "degraded", PART_SUMMARY)
            .await;
        for tool in ["edit", "read", "grep"] {
            session.works(tool, &fixture).await;
        }
        let lines = log_lines(&fixture, &["is damaged"]);
        assert_eq!(
            lines
                .iter()
                .filter(
                    |line| line.contains("a part of the database is damaged; calls that need it")
                )
                .count(),
            1,
            "{lines:#?}"
        );
        assert!(
            lines.iter().all(|line| line
                .contains("a part of the database is damaged; calls that need it")
                || (line.contains("native sandbox failed before command execution")
                    && line.contains(PART_REFUSAL))),
            "{lines:#?}"
        );
    });
}

/// Only a periodic job reads the write statistics; no call waits for it.
#[test]
fn damaged_database_page_that_only_housekeeping_reads_stops_no_edit_or_command() {
    runtime().block_on(async {
        let mut fixture = Fixture::new(Damage::Page("write_ledger_minutes"));
        fixture.fast_housekeeping = true;
        let mut session = Session::start(&fixture).await;
        session.bind(&fixture).await;
        session
            .damage_in_health(&fixture, "degraded", PART_SUMMARY)
            .await;
        for tool in ["edit", "bash", "read", "grep"] {
            session.works(tool, &fixture).await;
        }
        assert!(fixture.root.join("ran.txt").exists());
        session
            .damage_in_health(&fixture, "degraded", PART_SUMMARY)
            .await;
        assert!(session.module.0.try_wait().unwrap().is_none());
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

const STANDALONE_BASH: &str =
    r#"{"id":"bash","command":"bash","params":{"command":"echo ran > ran.txt"}}"#;

#[test]
fn damaged_database_is_refused_in_standalone_mode() {
    for damage in [Damage::Header, Damage::Truncated] {
        let fixture = Fixture::new(damage);
        let before = fixture.checksum();
        let mut aft = standalone(&fixture);
        let probe = fixture.root.join("probe.txt");
        let read = json!({"id": "read", "command": "read", "file": probe}).to_string();
        let undo = json!({"id": "undo", "command": "undo", "file": probe}).to_string();
        assert_eq!(aft.send(&read)["success"], true);
        for request in [edit_request(&fixture).as_str(), STANDALONE_BASH, &undo] {
            assert_refused(&aft.send(request), REFUSAL);
        }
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

/// An edit saves its copy for undo, with a row in this table, before it writes
/// the file.
#[test]
fn damaged_database_table_of_undo_copies_refuses_edits_but_not_commands() {
    let fixture = Fixture::new(Damage::Page("backups"));
    let mut aft = standalone(&fixture);
    for _ in 0..3 {
        assert_refused(&aft.send(&edit_request(&fixture)), PART_REFUSAL);
    }
    let history =
        json!({"id": "history", "command": "edit_history", "file": fixture.root.join("probe.txt")});
    let history = aft.send(&history.to_string());
    let copies = history["entries"].as_array().unwrap().len();
    assert!(copies <= 1, "each refused edit left a copy: {history}");
    let probe = fs::read_to_string(fixture.root.join("probe.txt")).unwrap();
    assert_eq!(probe, "alpha\nbeta\n");
    let bash = aft.send(STANDALONE_BASH);
    assert_eq!(bash["success"], true, "{bash}");
    assert!(aft.shutdown().success());
}

/// The doctor says that undo copies and finished commands survive when the
/// damaged database is set aside: they are files of their own.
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
        .env("USERPROFILE", home.path())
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
    let file = Path::new("~/data")
        .join("cortexkit")
        .join("aft")
        .join("aft.db");
    let named = format!("The file {} is damaged", file.display());
    assert!(
        detail
            .replace('\\', "/")
            .contains(&named.replace('\\', "/")),
        "{detail}"
    );
    // A public report gets these texts, so they never name the home folder.
    let commands = found["commands"].as_array().unwrap();
    assert_eq!(commands.len(), 1);
    let texts = format!("{} {detail} {commands:?}", found["summary"]);
    let name = home.path().file_name().unwrap().to_str().unwrap();
    assert!(!texts.contains(name), "{texts}");
    assert!(detail.contains("Nothing was changed."), "{detail}");
    assert_eq!(fs::read(&database).unwrap(), before);
}
