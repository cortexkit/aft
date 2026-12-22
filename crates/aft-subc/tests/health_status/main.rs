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
    synapse_embed, watcher_filter,
};
use aft_subc::testing::git_test_support;
use aft_tools::{
    commands, data_layer,
    tools_test_support::{test_app, test_context},
};

#[path = "../../src/subc/test_root_fixture.rs"]
mod test_root_fixture;

// Keep the names from the library harness for filters and subprocess entry points.
mod subc {
    use aft_subc::testing::{control_flags, route_key, BindTrust, RouteIdentity};
    use subc_protocol::{Frame, FrameType, PROTOCOL_VERSION};

    mod test_support {
        pub use crate::test_root_fixture::test_root;
        pub use aft_subc::testing::health_status::{route_identity, route_identity_with_harness};

        pub fn test_ctx() -> std::sync::Arc<crate::context::AppContext> {
            std::sync::Arc::new(crate::test_context(
                Box::new(crate::parser::TreeSitterProvider::new()),
                crate::config::Config::default(),
            ))
        }
    }

    mod health {
        use aft_engine::{
            context::{App, AppContext, Executor},
            executor::BindBlockerSnapshot,
            path_identity::ProjectRootId,
        };
        use aft_subc::testing::{health_status::*, RouteChannel};
        use serde_json::{json, Value};
        use std::{
            collections::HashMap,
            path::Path,
            sync::{atomic::Ordering, Arc},
            time::{Duration, Instant, SystemTime, UNIX_EPOCH},
        };
        use subc_protocol::{
            session::{HealthReport, HealthStatus},
            Frame,
        };

        mod changed_root_tests;
        mod compatibility_root_tests;
        mod findings_snapshot_tests;
        mod observability_retention_tests;
        mod plane_timing_tests;
        mod tests;
        mod watch_gap_tests;

        mod allocator {
            mod tests;
        }
        mod demand {
            mod tests;
        }
        mod dependencies {
            mod tests;
        }
        mod index_planes {
            mod tests;
        }
        mod reply_tracking {
            mod tests;
        }
        mod root_evidence {
            mod tests;
        }
        mod storage_disk {
            mod tests;
        }
    }

    mod perf_sweep {
        mod tests;
    }

    mod push {
        mod tests;
    }

    mod installed_routes {
        mod tests;
    }

    mod tool_provider {
        mod route_tests;
    }
}
