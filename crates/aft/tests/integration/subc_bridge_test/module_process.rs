use std::fs;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::Duration;

use subc_protocol::PROTOCOL_VERSION;
use subc_transport::connection_file::{self, ConnectionInfo, Endpoint, SCHEMA_VERSION};
use tokio::net::{TcpListener, TcpStream};

use crate::test_helpers::aft_binary::aft_binary;

use super::{accept_fake_module, FAKE_DAEMON_VERSION};

/// Owns the shipped AFT process behind the fake daemon.
pub(super) struct Module(pub(super) Child);

impl Drop for Module {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

impl Module {
    pub(super) async fn start(
        home: &Path,
        root: &Path,
        storage: &Path,
        maintenance_ms: &str,
    ) -> (Self, TcpStream) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let key = vec![0x42; subc_transport::KEY_LEN];
        let daemon_id = [0x24; subc_transport::DAEMON_ID_LEN];
        let path = home.join("connection.json");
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
        let log = home.join("module.log");
        let module = Self(
            Command::new(aft_binary())
                .arg("--subc")
                .arg(path)
                .current_dir(root)
                .env_remove("SUBC_MODULE_ID")
                .env_remove("SUBC_LAUNCH_NONCE")
                .env("HOME", home)
                .env("USERPROFILE", home)
                .env("XDG_CONFIG_HOME", home.join("config"))
                .env("XDG_DATA_HOME", home.join("data"))
                .env("AFT_CACHE_DIR", home.join("cache"))
                .env("AFT_STORAGE_DIR", storage)
                .env("AFT_TEST_DISABLE_FILE_WATCHER", "1")
                .env("AFT_TEST_MAINTENANCE_INTERVAL_MS", maintenance_ms)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(fs::File::create(&log).unwrap())
                .spawn()
                .unwrap(),
        );
        let (stream, _) = tokio::time::timeout(
            Duration::from_secs(30),
            accept_fake_module(&listener, &key, &daemon_id, &[], false),
        )
        .await
        .unwrap_or_else(|_| panic!("the module did not register: {:?}", fs::read_to_string(log)));
        (module, stream)
    }
}
