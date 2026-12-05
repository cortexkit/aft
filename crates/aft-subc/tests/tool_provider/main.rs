#[cfg(target_os = "linux")]
use aft_base::executable_cache;
use aft_base::protocol;
use aft_base::{
    config, config_fix, config_resolve, feature_config, harness, pending_response,
    persistence_gate, test_support, tool_gate,
};
use aft_engine::test_bridge::test_env;
use aft_engine::{
    access_policy, backup, bash_background, db, exec_remote, executor, gh_shim_relay, hashline,
    late_result_bus, logging, output_store, page_collect, parser, sandbox_spawn,
};
use aft_tools::tools_test_support::{self, test_app, test_context};
use aft_tools::{commands, response_finalize, subc_format, subc_translate};

#[global_allocator]
static TEST_ALLOCATOR: aft_base::test_allocations::CountingAllocator =
    aft_base::test_allocations::CountingAllocator;

// Match the original module paths, including the cold-catalog subprocess entry.
mod subc {
    use aft_base::protocol::{RawRequest, Response};
    use aft_engine::{
        context::{AppContext, Executor},
        executor::Lane,
        path_identity::ProjectRootId,
    };
    use aft_subc::testing::provider::*;
    use aft_subc::testing::{
        access_grants, control_flags, drain, handle_tool_call, installed_routes, persistence,
        principal_id, readiness, remote_policy, route_key, run_module_loop, run_scope,
        stop_session,
        wire::{self, WriterFrame},
        ActiveToolCalls, AuthenticatedPrincipal, BindTrust, DecodedFrame, DeferredResponseSender,
        DispatchPathMetrics, PendingDeferredSetups, PersistentCancelSignal, QuiescedLsp,
        ReclaimedRoutes, RouteChannel, RouteIdentity, RouteIdentityData, HELLO_CORR,
    };
    use aft_tools::run_tool_call::{PhaseTrace, ToolCallResult};
    use serde_json::{json, Value};
    use std::{
        collections::{HashMap, HashSet},
        path::Path,
        sync::{
            atomic::{AtomicU64, Ordering},
            Arc, LazyLock, Mutex as StdMutex,
        },
        time::{Duration, Instant},
    };
    use subc_protocol::{
        ErrorBody, Frame, FrameType, ModuleHelloAckBody, Principal, PROTOCOL_VERSION,
    };
    use subc_transport::{read_frame, write_frame};
    use tokio::sync::{mpsc, oneshot, Notify};

    mod call_yield {
        pub use cortexkit_role_tool_provider::CALL_YIELD_V1 as CALL_YIELD;
    }
    mod result_body {
        pub use aft_base::protocol::RESULT_FORMAT;
    }
    mod bash_selector_tests {
        pub use aft_subc::testing::shell_fixture_arguments;
    }

    mod test_support {
        pub use aft_subc::testing::provider::fixtures::*;

        pub fn test_ctx() -> std::sync::Arc<aft_engine::context::AppContext> {
            std::sync::Arc::new(crate::test_context(
                Box::new(crate::parser::TreeSitterProvider::new()),
                crate::config::Config::default(),
            ))
        }
    }

    mod manifest {
        use super::*;
        use aft_subc::subc::manifest::*;
        use aft_subc::testing::provider::manifest::*;
        use subc_protocol::manifest::{ExecutionMode, ManagementOperationKind, ProviderRole, Tool};
        mod tests;
    }

    mod tool_provider {
        pub(super) use aft_subc::testing::provider::tool_provider::*;
        use cortexkit_role_tool_provider::{
            call::SchemaPin,
            catalog::{schema_digest, system_text_digest, CatalogAnswer},
            errors,
        };
        use serde_json::{json, Value};
        use std::{
            collections::BTreeMap,
            path::Path,
            time::{Duration, Instant},
        };
        use subc_protocol::ErrorBody;

        mod guidance {
            use super::{json, CatalogPreset};
            pub(super) use aft_subc::testing::provider::tool_provider::guidance::*;
            use cortexkit_persona::RenderLimits;
            mod tests;
        }
        mod guidance_text_tests;
        mod metadata_lane_tests;
        mod tests;
        pub(super) mod versions {
            use super::{
                served_tools, BTreeMap, CallerRole, CatalogPreset, ErrorBody, SchemaPin, ServedTool,
            };
            pub(in crate::subc) use aft_subc::testing::provider::tool_provider::versions::*;
            use cortexkit_role_tool_provider::{
                call::{ToolCallRequest, ToolMajorPin},
                catalog::{CatalogTool, ToolVersion},
            };
            use serde_json::{json, Value};
            mod tests;
        }
    }

    mod tool_views {
        use super::{rich_ui::notices, tool_provider::versions};
        pub(super) use aft_subc::testing::provider::tool_views::*;
        use cortexkit_role_tool_provider::{
            call::{SchemaPin, ToolMajorPin},
            catalog::{CatalogTool, ToolVersion},
            views::ViewManifest,
        };
        use serde_json::Value;
        use std::collections::{BTreeMap, BTreeSet};
        #[path = "tool_views_bus_tests.rs"]
        mod bus_tests;
        mod checker;
        mod revision_tests;
        mod tests;
    }

    mod remote_calls {
        use super::*;
        use aft_subc::testing::provider::remote_calls::*;
        use cortexkit_project_identity::{EnumerateReply, RootKeyKind as RegistryKeyKind};
        use subc_protocol::scope::ScopeStamp;
        mod remote_bash {
            pub(super) use aft_subc::testing::provider::remote_calls::remote_bash::*;
            use serde_json::json;
            mod tests;
        }
        #[path = "remote_calls_tests.rs"]
        mod tests;
        #[path = "remote_wire_tests.rs"]
        mod wire_tests;
    }

    mod codemode {
        use super::*;
        use aft_subc::testing::codemode::*;
        use aft_subc::testing::provider::codemode::*;
        #[path = "codemode_tests.rs"]
        mod tests;
    }
}
