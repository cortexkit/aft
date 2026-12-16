//! Compiled by each test harness so tempfile only needs to be a dev-dependency.

use aft_engine::path_identity::ProjectRootId;

pub fn test_root(name: &str) -> (tempfile::TempDir, ProjectRootId) {
    let dir = tempfile::Builder::new()
        .prefix(name)
        .tempdir()
        .expect("temp root");
    let root = ProjectRootId::from_path(dir.path()).expect("project root id");
    (dir, root)
}
