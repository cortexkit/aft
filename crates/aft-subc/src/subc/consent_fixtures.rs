//! Fixtures shared by unit tests and the consent suite.

use aft_engine::path_identity::ProjectRootId;
#[cfg(feature = "test-hooks")]
use serde_json::{json, Value};

#[cfg(feature = "test-hooks")]
pub fn shell_fixture_arguments(name: &str, mut arguments: Value) -> Value {
    if let Some(args) = arguments.as_object_mut().filter(|_| name == "bash") {
        args.entry("description")
            .or_insert_with(|| json!("Run the shell fixture"));
    }
    arguments
}

pub fn test_root(name: &str) -> (tempfile::TempDir, ProjectRootId) {
    let dir = tempfile::Builder::new()
        .prefix(name)
        .tempdir()
        .expect("temp root");
    let root = ProjectRootId::from_path(dir.path()).expect("project root id");
    (dir, root)
}
