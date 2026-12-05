use aft_base::protocol;
use aft_base::{config, harness, pending_response, test_support, tool_gate};
use aft_engine::test_bridge::test_env;
use aft_engine::{
    access_policy, bash_background, db, exec_remote, executor, gh_shim_relay, late_result_bus,
    logging, output_store, parser, sandbox_spawn,
};
use aft_tools::tools_test_support::{test_app, test_context};
use aft_tools::{commands, subc_translate};
use cortexkit_occipital_lang as occipital_lang;
use cortexkit_occipital_registry as occipital_registry;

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
        control_flags, principal_id, readiness, route_key, run_module_loop, run_scope,
        stop_session, wire, BindTrust, DispatchPathMetrics, RouteChannel, RouteIdentity,
        RouteIdentityData,
    };
    use aft_tools::run_tool_call::{PhaseTrace, ToolCallResult};
    use serde_json::{json, Value};
    use std::{
        collections::{HashMap, HashSet},
        path::{Path, PathBuf},
        sync::{
            atomic::{AtomicU64, Ordering},
            Arc, LazyLock, Mutex as StdMutex,
        },
        time::{Duration, Instant},
    };
    use subc_protocol::{ErrorBody, Frame, FrameType, ModuleHelloAckBody, PROTOCOL_VERSION};
    use subc_transport::{read_frame, write_frame};
    use tokio::sync::{mpsc, oneshot};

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
        use subc_protocol::manifest::{ExecutionMode, ManagementOperationKind, Tool};
        mod tests;
    }

    mod tool_provider {
        pub(super) use aft_subc::testing::provider::tool_provider::*;
        use cortexkit_role_tool_provider::{
            call::SchemaPin,
            catalog::{composition_digest, schema_digest, CatalogTool},
            errors, SystemTextFacts,
        };
        use serde_json::{json, Value};
        use std::{
            collections::{BTreeMap, HashMap},
            path::Path,
            time::{Duration, Instant},
        };

        mod guidance {
            use super::{json, CatalogPreset, SystemTextFacts};
            pub(super) use aft_subc::testing::provider::tool_provider::guidance::*;
            mod tests;
        }
        mod guidance_text_tests;
        mod metadata_lane_tests;
        mod tests;
        mod versions {
            pub(in crate::subc) use aft_subc::testing::provider::tool_provider::versions::*;
            use cortexkit_role_tool_provider::{
                call::{ToolCallRequest, ToolMajorPin, VersionedSchemaPin},
                catalog::ToolVersion,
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
        use std::{borrow::Cow, collections::BTreeMap};
        #[path = "tool_views_bus_tests.rs"]
        mod bus_tests;
        mod checker;
        mod revision_tests;
        mod tests;
    }

    mod remote_calls {
        use super::*;
        use aft_subc::testing::provider::remote_calls::*;
        use cortexkit_project_identity::EnumerateReply;
        use subc_protocol::scope::{
            FederatedPeerClass, FederatedProject, RemoteClaim, RootKeyKind, ScopeKind, ScopeStamp,
        };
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
