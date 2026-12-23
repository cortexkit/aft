//! A running process removes stored data that nothing can use any more.

use std::time::{Duration, Instant, SystemTime};

use serde_json::json;

use super::helpers::AftProcess;

#[test]
fn storage_maintenance_removes_expired_downloads_without_a_tool_call() {
    let project = tempfile::tempdir().expect("project dir");
    let storage = tempfile::tempdir().expect("storage dir");
    let cache = storage.path().join("url_cache");
    std::fs::create_dir_all(&cache).unwrap();
    let page = |name: &str, hours: u64| {
        let path = cache.join(name);
        std::fs::File::create(&path)
            .unwrap()
            .set_modified(SystemTime::now() - Duration::from_secs(hours * 60 * 60))
            .unwrap();
        path
    };
    let expired = page("00000000000000aa.md", 48);
    let fresh = page("00000000000000bb.md", 1);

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
    while expired.exists() {
        assert!(Instant::now() < deadline, "maintenance never removed it");
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(fresh.exists());
}
