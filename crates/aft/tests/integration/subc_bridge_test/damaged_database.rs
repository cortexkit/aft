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
    Page,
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
        Self { home, root, storage, db }
    }

    fn checksum(&self) -> String {
        blake3::hash(&fs::read(&self.db).unwrap()).to_hex().to_string()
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
    let page_size: usize = conn.pragma_query_value(None, "page_size", |r| r.get(0)).unwrap();
    let page: usize = conn.query_row(
        "SELECT rootpage FROM sqlite_schema WHERE name = 'idx_bash_tasks_terminal_retention'",
        [],
        |r| r.get(0),
    ).unwrap();
    drop(conn);
    let mut bytes = fs::read(path).unwrap();
    assert!(bytes.starts_with(b"SQLite format 3\0"));
    match damage {
        Damage::Header => bytes[..100].fill(0xa7),
        Damage::Page => {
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

async fn spawn_module(fixture: &Fixture) -> (Module, TcpListener, Vec<u8>, [u8; subc_transport::DAEMON_ID_LEN]) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let key = vec![0x42; subc_transport::KEY_LEN];
    let daemon_id = [0x24; subc_transport::DAEMON_ID_LEN];
    let path = fixture.home.path().join("connection.json");
    connection_file::write_atomic(&path, &ConnectionInfo {
        schema: SCHEMA_VERSION,
        wire_version: Some(PROTOCOL_VERSION),
        endpoints: vec![Endpoint { host: "127.0.0.1".into(), port: listener.local_addr().unwrap().port() }],
        key: key.clone(),
        daemon_id,
        pid: std::process::id(),
        daemon_ver: FAKE_DAEMON_VERSION.into(),
    }).unwrap();
    let module = Command::new(aft_binary())
        .arg("--subc").arg(path)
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
        .spawn().unwrap();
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
        } else if frame.header.corr == corr && matches!(frame.header.ty, FrameType::Response | FrameType::Error) {
            return frame;
        }
    }
}
