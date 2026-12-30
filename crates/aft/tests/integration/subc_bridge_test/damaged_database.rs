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

#[derive(Clone, Copy, Debug)]
enum Damage {
    Header,
    /// The root page of a table that is read while a project is bound.
    Page,
    /// The root page of a table that is first read by a later call.
    LatePage,
    Empty,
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
    let table = if matches!(damage, Damage::LatePage) {
        "backups"
    } else {
        "bash_tasks"
    };
    let page: i64 = conn
        .query_row(
            "SELECT rootpage FROM sqlite_schema WHERE name = ?1",
            [table],
            |r| r.get(0),
        )
        .unwrap();
    drop(conn);
    let (page, page_size) = (page as usize, page_size as usize);
    let mut bytes = fs::read(path).unwrap();
    assert!(bytes.starts_with(b"SQLite format 3\0"));
    match damage {
        Damage::Header => bytes[..100].fill(0xa7),
        Damage::Page | Damage::LatePage => {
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

const CALLS: [&str; 7] = [
    "read",
    "grep",
    "edit",
    "bash",
    "bash_status",
    "undo",
    "read",
];

fn arguments(name: &str, fixture: &Fixture) -> Value {
    let probe = fixture.root.join("probe.txt");
    match name {
        "read" => json!({ "path": probe }),
        "grep" => json!({ "pattern": "alpha" }),
        "edit" => {
            json!({ "path": probe, "edits": [{ "oldString": "beta", "newString": "gamma" }] })
        }
        "bash" => json!({ "command": "echo ran > ran.txt", "description": "Writing a marker" }),
        "bash_status" => json!({ "taskId": "bash-0000000000000001" }),
        "undo" => json!({ "op": "undo", "path": probe }),
        other => unreachable!("{other}"),
    }
}

fn clip(value: &Value) -> String {
    value.to_string().chars().take(700).collect()
}

async fn observe(damage: Damage) {
    let fixture = Fixture::new(damage);
    let before = fixture.checksum();
    let (mut module, listener, key, daemon_id) = spawn_module(&fixture).await;
    let (mut stream, hello) = tokio::time::timeout(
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
    .expect("module registers");
    let mut ready = hello.manifest.ready;
    println!("## {damage:?}: registered ready={ready:?}");
    for corr in 10..14 {
        println!(
            "health before bind: {}",
            clip(&health(&mut stream, corr, &mut ready).await)
        );
        tokio::time::sleep(Duration::from_millis(1500)).await;
    }
    println!(
        "ready={ready:?} files={:?} unchanged={}",
        fixture.files(),
        before == fixture.checksum()
    );
    send_route_bind(&mut stream, 1, 20, &fixture.root).await;
    let frame = reply(&mut stream, 20, &mut ready).await;
    println!(
        "bind: {:?} {}",
        frame.header.ty,
        clip(&tool_result_body(&frame))
    );
    for (index, name) in CALLS.into_iter().enumerate() {
        let corr = 100 + index as u64;
        let tool = if name == "undo" { "safety" } else { name };
        send_registered_tool_call(&mut stream, 1, corr, tool, arguments(name, &fixture), true)
            .await;
        let frame = reply(&mut stream, corr, &mut ready).await;
        println!(
            "{name}: {:?} {}",
            frame.header.ty,
            clip(&tool_result_body(&frame))
        );
    }
    tokio::time::sleep(Duration::from_secs(4)).await;
    println!(
        "health after: {}",
        clip(&health(&mut stream, 200, &mut ready).await)
    );
    println!(
        "alive={:?} files={:?} unchanged={} probe={:?} ran={}",
        module.0.try_wait().unwrap(),
        fixture.files(),
        before == fixture.checksum(),
        fs::read_to_string(fixture.root.join("probe.txt")),
        fixture.root.join("ran.txt").exists()
    );
    let log = fs::read_to_string(fixture.home.path().join("module.log")).unwrap();
    for line in log
        .lines()
        .filter(|l| l.contains("database") || l.contains("aft.db") || l.contains("malformed"))
        .take(40)
    {
        println!("  log: {}", line.chars().take(400).collect::<String>());
    }
}

fn observe_standalone(damage: Damage) {
    let fixture = Fixture::new(damage);
    let before = fixture.checksum();
    let mut aft = AftProcess::spawn_with_env(&[
        ("AFT_STORAGE_DIR", fixture.storage.as_os_str()),
        (
            "AFT_CACHE_DIR",
            fixture.home.path().join("cache").as_os_str(),
        ),
    ]);
    println!("## standalone {damage:?}");
    println!("configure: {}", clip(&aft.configure(&fixture.root)));
    std::thread::sleep(Duration::from_secs(2));
    let probe = fixture.root.join("probe.txt");
    for request in [
        json!({"id": "1", "command": "read", "file": probe}),
        json!({"id": "2", "command": "edit_match", "file": probe, "match": "beta", "replacement": "gamma"}),
        json!({"id": "3", "command": "bash", "params": {"command": "echo ran > ran.txt"}}),
        json!({"id": "4", "command": "bash_status", "params": {"task_id": "bash-0000000000000001"}}),
        json!({"id": "5", "command": "undo", "file": probe}),
        json!({"id": "6", "command": "status"}),
    ] {
        let answer = aft.send(&request.to_string());
        println!("{}: {}", request["command"], clip(&answer));
    }
    println!(
        "files={:?} unchanged={}",
        fixture.files(),
        before == fixture.checksum()
    );
    println!("exit={:?}", aft.shutdown());
}

#[test]
fn damaged_database_observed() {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap();
    for damage in [
        Damage::Header,
        Damage::Page,
        Damage::LatePage,
        Damage::Empty,
        Damage::Truncated,
    ] {
        runtime.block_on(observe(damage));
        observe_standalone(damage);
    }
}
