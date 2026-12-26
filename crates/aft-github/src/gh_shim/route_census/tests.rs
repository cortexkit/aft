use super::*;
use crate::gh_shim::relay_client::tests::FakeRelayDaemon;
use serde_json::json;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Instant;

struct Fixture {
    directory: tempfile::TempDir,
    connection_file: PathBuf,
    daemon: FakeRelayDaemon,
}

impl Fixture {
    fn new() -> Self {
        let directory = tempfile::tempdir().unwrap();
        let connection_file = directory.path().join("connection.json");
        let daemon = FakeRelayDaemon::spawn(Arc::new(|_: &Value| json!(null)));
        daemon.write_connection_file(&connection_file);
        Self {
            directory,
            connection_file,
            daemon,
        }
    }

    fn paths(&self) -> StatePaths {
        StatePaths::from_root(self.directory.path().join("state"))
    }
}

#[test]
fn discovery_asks_for_aft_alone_and_leaves_the_note_to_the_status() {
    for whole_lists_only in [false, true] {
        let fixture = Fixture::new();
        fixture
            .daemon
            .whole_lists_only
            .store(whole_lists_only, Ordering::SeqCst);
        let paths = fixture.paths();
        let found = probe_governance(
            &paths,
            &fixture.connection_file,
            fixture.directory.path(),
            Instant::now() + Duration::from_secs(30),
            "agent-x",
        );
        assert!(
            matches!(&found, ProbeResult::Ready { module_id } if module_id == "aft"),
            "{found:?}"
        );
        assert_eq!(fixture.daemon.listed_for(), [Some("aft".to_string())]);
        assert_eq!(unexpected_gh_route_advertisers(&paths), None);

        // `gh --status` has to look at every module.
        update_from(&paths, &fixture.connection_file);
        assert_eq!(fixture.daemon.listed_for().last(), Some(&None));
        assert_eq!(
            unexpected_gh_route_advertisers(&paths),
            Some(vec!["other".to_string()])
        );
    }
}

#[test]
fn the_status_neither_waits_for_nor_forgets_a_service_that_is_away() {
    let fixture = Fixture::new();
    let paths = fixture.paths();
    record_unexpected_gh_route_advertisers(&paths, &["noted-before".to_string()]);
    // A process number that no system gives out stands for a service that ended.
    let mut service =
        subc_transport::connection_file::read_for_client(&fixture.connection_file).unwrap();
    service.pid = i32::MAX as u32;
    subc_transport::connection_file::write_atomic(&fixture.connection_file, &service).unwrap();
    for connection_file in [
        fixture.connection_file.clone(),
        fixture.directory.path().join("missing.json"),
    ] {
        update_from(&paths, &connection_file);
    }
    assert_eq!(*fixture.daemon.connections.lock().unwrap(), 0);
    assert_eq!(
        unexpected_gh_route_advertisers(&paths),
        Some(vec!["noted-before".to_string()])
    );
}
