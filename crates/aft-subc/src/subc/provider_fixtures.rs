//! Context, bind configuration, and request metadata shared by the test harnesses.

use super::*;

pub fn test_ctx() -> Arc<AppContext> {
    Arc::new(aft_tools::tools_test_support::test_context(
        Box::new(aft_engine::parser::TreeSitterProvider::new()),
        crate::config::Config::default(),
    ))
}

/// Write user configuration with indexes and views disabled for transport tests.
/// Default configure can start index builds that these tests do not exercise.
pub fn bind_config_without_indexes(root: &std::path::Path) -> std::path::PathBuf {
    let path = root.join("protocol-user-config.json");
    std::fs::write(
        &path,
        r#"{"indexes":{"trigram":false,"semantic":false,"callgraph":false}}"#,
    )
    .unwrap();
    path
}

/// Frame metadata for a tracked request in tests that never write its frame.
pub fn test_request_meta() -> RequestFrameMeta {
    RequestFrameMeta {
        ver: PROTOCOL_VERSION,
        flags: Flags::new(false, Priority::Interactive, false),
        deadline: None,
    }
}
