#[cfg(unix)]
use aft_base::posix_spawn;
use aft_base::{
    cold_build_limiter, config, developer_tools, inspect_category, protocol, storage_path,
    task_watch_lines,
};
use aft_engine::{
    bash_background, blocking_wait, context, db, executor, gh_shim, hashline, inspect,
    lifecycle_census, lsp, memory, memory_census, parser, persisted_format, project_content,
    root_cache, root_identity, semantic_admission, semantic_index, standing_roots, status_push,
    synapse_embed, test_bridge::test_env, watcher_filter,
};
use aft_tools::{
    commands, data_layer,
    tools_test_support::{test_app, test_context},
};

// Keep the names from the library harness for filters and subprocess entry points.
mod subc {
    use aft_subc::testing::{control_flags, route_key, BindTrust, RouteIdentity};
    use subc_protocol::{Frame, FrameType, PROTOCOL_VERSION};

    mod test_support {
        pub use aft_subc::testing::{
            health_status::{route_identity, route_identity_with_harness},
            test_root,
        };

        pub fn test_ctx() -> std::sync::Arc<crate::context::AppContext> {
            std::sync::Arc::new(crate::test_context(
                Box::new(crate::parser::TreeSitterProvider::new()),
                crate::config::Config::default(),
            ))
        }
    }

    mod health {
        use aft_engine::{
            context::{App, AppContext, Executor, RootHealthSnapshot},
            executor::BindBlockerSnapshot,
            path_identity::ProjectRootId,
        };
        use aft_subc::testing::{health_status::*, RouteChannel};
        use serde_json::{json, Value};
        use std::{
            collections::{BTreeMap, HashMap},
            path::Path,
            sync::{
                atomic::{AtomicU64, Ordering},
                Arc, Mutex as StdMutex,
            },
            time::{Duration, Instant, SystemTime, UNIX_EPOCH},
        };
        use subc_protocol::{
            health::{HealthReport, HealthStatus},
            Frame,
        };

        mod compatibility_root_tests;
        mod findings_snapshot_tests;
        mod observability_retention_tests;
        mod plane_timing_tests;
        mod tests;
    }

    mod perf_sweep {
        mod tests;
    }
}
