//! A running process removes stored data that nothing can use any more.

use std::path::PathBuf;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::json;

use super::helpers::AftProcess;

#[test]
fn storage_maintenance_removes_stale_data_without_a_tool_call() {
    let project = tempfile::tempdir().expect("project dir");
    let storage = tempfile::tempdir().expect("storage dir");
    let cache = storage.path().join("url_cache");
    std::fs::create_dir_all(&cache).unwrap();
    let write = |path: PathBuf, content: &str, at: SystemTime| {
        std::fs::write(&path, content).unwrap();
        let file = std::fs::File::options().write(true).open(&path).unwrap();
        file.set_modified(at).unwrap();
        path
    };
    let hours_ago = |hours: u64| SystemTime::now() - Duration::from_secs(hours * 60 * 60);
    let page = |name: &str, hours: u64| write(cache.join(name), "", hours_ago(hours));
    let session = |name: &str, hours: u64| {
        let folder = storage.path().join("opencode/backups").join(name);
        std::fs::create_dir_all(&folder).unwrap();
        let at = hours_ago(hours);
        let secs = at.duration_since(UNIX_EPOCH).unwrap().as_secs();
        let marker = json!({ "last_accessed": secs }).to_string();
        write(folder.join("session.json"), &marker, at);
        folder
    };
    let expired = page("00000000000000aa.md", 48);
    let fresh = page("00000000000000bb.md", 1);
    let unused = session("unused", 73);
    let yesterday = session("yesterday", 30);

    let mut aft = AftProcess::spawn_with_env(&[
        ("AFT_CACHE_DIR", storage.path().as_os_str()),
        (
            "AFT_TEST_MAINTENANCE_INTERVAL_MS",
            std::ffi::OsStr::new("100"),
        ),
    ]);
    let response = aft.send(
        &json!({
            "id": "cfg",
            "command": "configure",
            "harness": "opencode",
            "project_root": project.path(),
            "storage_dir": storage.path(),
        })
        .to_string(),
    );
    assert_eq!(response["success"], true, "configure failed: {response:?}");

    let deadline = Instant::now() + Duration::from_secs(60);
    while expired.exists() || unused.exists() {
        assert!(Instant::now() < deadline, "maintenance never removed it");
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(fresh.exists());
    // Both sessions were looked at in one run, before the downloads.
    assert!(yesterday.exists());
}
