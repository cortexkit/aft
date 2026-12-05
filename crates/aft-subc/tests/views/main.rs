// Keep the library test names when selecting suites and re-entering the harness.
#![allow(dead_code)]

#[global_allocator]
static TEST_ALLOCATOR: aft_base::test_allocations::CountingAllocator =
    aft_base::test_allocations::CountingAllocator;

#[cfg(unix)]
use aft_base::bounded_io;
use aft_base::config;
#[cfg(unix)]
use aft_base::executable_cache;
use aft_base::harness;
use aft_base::launch_nonce;
#[cfg(unix)]
use aft_base::log_ctx;
use aft_base::log_redact;
use aft_base::pending_response;
use aft_base::policy_path;
use aft_base::protocol;
#[cfg(unix)]
use aft_base::test_gate;
use aft_base::test_support;
#[cfg(unix)]
use aft_base::worker_jail_canary;
#[cfg(unix)]
use aft_db::sandbox_profile;
use aft_engine::access_policy;
use aft_engine::bash_background;
use aft_engine::blocking_wait;
use aft_engine::context;
use aft_engine::db;
use aft_engine::edit;
use aft_engine::executor;
use aft_engine::hashline;
use aft_engine::late_result_bus;
use aft_engine::parser;
use aft_engine::path_identity;
use aft_engine::runtime_drain;
use aft_engine::sandbox_spawn;
use aft_engine::test_bridge::test_env;
use aft_engine::watcher_filter;
use aft_tools::tools_test_support::{self, test_app, test_context};
use aft_tools::{commands, data_layer, response_finalize, run_tool_call, subc_format};

mod subc {
    #[path = "../../../src/subc/test_support_route.rs"]
    mod test_support;
    use self::health::DispatchPathMetrics;

    use crate::context::AppContext;
    use crate::context::Executor;
    use crate::executor::Lane;
    use crate::path_identity::ProjectRootId;
    use crate::protocol::{RawRequest, Response};
    use crate::run_tool_call::{prepare_tool_call, PhaseTrace, ToolCallContext, ToolCallResult};
    use crate::sandbox_spawn::{AuthenticatedPrincipal, PrincipalTrust};
    use active_calls::*;
    use aft_base::subc_fake;

    pub(crate) use aft_subc::subc::*;
    use aft_subc::testing as consent_fixtures;
    #[cfg(unix)]
    use aft_subc::testing::views::PlainToolRun;
    use aft_subc::testing::views::{
        admit_confined_call_name, decode_legacy_route_request, deliver_resolved_subc_response,
        handle_tool_call_with_capabilities, project_held_ledger_result, submit_provider_read,
        ResolvedSubcResponse, RouteRequest,
    };
    pub(crate) use aft_subc::testing::{
        control_flags, route_key,
        wire::{build_tool_response_frame, WriterFrame},
        DecodedFrame, DeferredResponseSender, PendingDeferredSetups, PersistentCancelSignal,
        ReclaimedRoutes,
    };
    use installed_routes::RouteIdentity;

    use root_maintenance::*;
    use root_presence::RootPresence;
    use root_reaping::*;

    use route_state::*;
    use route_trust::BindTrust;

    use serde_json::{json, Value};
    use std::collections::{HashMap, HashSet};

    use std::path::{Path, PathBuf};
    use std::sync::atomic::AtomicBool;
    use std::sync::{Arc, Mutex as StdMutex, OnceLock};
    use std::time::{Duration, Instant};

    use subc_protocol::{
        ErrorBody, Flags, Frame, FrameType, ModuleHelloAckBody, Principal, Priority,
        PROTOCOL_VERSION,
    };
    #[cfg(unix)]
    use tokio::sync::oneshot;
    use tokio::sync::{mpsc, Notify};

    mod views_idle_checkout_tests;

    pub(crate) mod access_grants {
        pub(crate) use aft_subc::testing::views::subc::access_grants::*;
    }

    pub(crate) mod active_calls {
        pub(crate) use aft_subc::testing::views::subc::active_calls::*;
    }

    pub(crate) mod call_policy {
        pub(crate) use aft_subc::testing::views::subc::call_policy::*;
    }

    pub(crate) mod carrier_read_only {
        pub(crate) use aft_subc::testing::views::subc::carrier_read_only::*;
    }

    pub(crate) mod consent {
        pub(crate) use aft_subc::testing::views::subc::consent::*;
    }

    pub(crate) mod drain {
        pub(crate) use aft_subc::testing::views::subc::drain::*;
    }

    pub(crate) mod health {
        pub(crate) use aft_subc::testing::views::subc::health::*;
    }

    pub(crate) mod installed_routes {
        pub(crate) use aft_subc::testing::views::subc::installed_routes::*;
    }

    pub(crate) mod manifest {
        pub(crate) use aft_subc::testing::views::subc::manifest::*;
    }

    pub(crate) mod persistence {
        pub(crate) use aft_subc::testing::views::subc::persistence::*;
    }

    pub(crate) mod remote_policy {
        pub(crate) use aft_subc::testing::views::subc::remote_policy::*;
    }

    pub(crate) mod rich_ui {
        pub(crate) mod admission {
            pub(crate) use aft_subc::testing::views::subc::rich_ui::admission::*;
            use serde_json::Value;
            use subc_protocol::ErrorBody;
            mod tests;
        }

        pub(crate) mod authorization {
            pub(crate) use aft_subc::testing::views::subc::rich_ui::authorization::*;
        }

        pub(crate) mod bash_output {
            pub(crate) use aft_subc::testing::views::subc::rich_ui::bash_output::*;
            use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
            use serde_json::{json, Value};

            mod tests;
        }

        pub(crate) mod bash_watch {
            use crate::blocking_wait::ReplyBudget;
            pub(crate) use aft_subc::testing::views::subc::rich_ui::bash_watch::*;
            use serde_json::json;
            use std::time::{Duration, Instant};
            mod tests;
        }

        pub(crate) mod carrier {
            use super::operations;
            use crate::protocol::Response;
            pub(crate) use aft_subc::testing::views::subc::rich_ui::carrier::*;
            use serde_json::{json, Value};
            mod tests;
        }

        pub(crate) mod display {
            use super::{
                outbox::{self, Identity, Outbox},
                records,
            };
            use crate::bash_background::frames::BashBodies;
            use crate::bash_background::frames::TaskDisplay;
            use crate::late_result_bus::display::declared_display;
            use aft_engine::test_bridge::bash_remote::bash_bodies;
            pub(crate) use aft_subc::testing::views::subc::rich_ui::display::*;
            use cortexkit_role_tool_display::DisplayKind;
            use counters::Counter::*;

            use serde_json::{json, Value};

            use std::path::PathBuf;
            use std::sync::{Arc, Mutex};
            use std::time::Instant;
            use subc_protocol::Principal;
            mod scheduler_tests;
            mod tests;

            pub(crate) mod bash_tail {
                pub(crate) use aft_subc::testing::views::subc::rich_ui::display::bash_tail::*;
            }

            pub(crate) mod counters {
                pub(crate) use aft_subc::testing::views::subc::rich_ui::display::counters::*;
            }

            pub(crate) mod edit_hunks {
                pub(crate) use aft_subc::testing::views::subc::rich_ui::display::edit_hunks::*;
                use serde_json::json;
                mod tests;
            }

            pub(crate) mod notice_pull {
                use crate::late_result_bus::NoticeViewsReady;
                use crate::subc::rich_ui::notices::PullRecord;
                pub(crate) use aft_subc::testing::views::subc::rich_ui::display::notice_pull::*;
                use std::time::{Duration, Instant};
                mod tests;
            }
        }

        pub(crate) mod jcs_number {
            pub(crate) use aft_subc::testing::views::subc::rich_ui::jcs_number::*;
            mod tests;
        }

        pub(crate) mod notices {
            use crate::bash_background::persistence::PersistedTask;
            use crate::protocol::PushFrame;
            pub(crate) use aft_subc::testing::views::subc::rich_ui::notices::*;
            use cortexkit_role_tool_display::{NoticeBody, NoticeWrite, MAX_NOTICE_RECORD_BYTES};
            use serde_json::json;
            use sha2::{Digest, Sha256};
            use subc_protocol::Principal;
            pub(crate) use views::view;
            mod tests;

            pub(crate) mod views {
                pub(crate) use aft_subc::testing::views::subc::rich_ui::notices::views::*;
            }
        }

        pub(crate) mod operations {
            pub(crate) use aft_subc::testing::views::subc::rich_ui::operations::*;
        }

        pub(crate) mod outbox {
            use super::display::counters::Counter::*;
            pub(crate) use crate::bash_background::frames::Identity;
            pub(crate) use aft_subc::testing::views::subc::rich_ui::outbox::*;
            use cortexkit_role_tool_display::DisplayKind;

            use serde_json::{json, Value};

            use std::time::{Duration, Instant};
            use subc_protocol::Principal;
            mod tests;

            pub(crate) mod reads {
                pub(crate) use aft_subc::testing::views::subc::rich_ui::outbox::reads::*;
                use std::time::{Duration, Instant};
                mod tests;
            }
        }

        pub(crate) mod records {
            pub(crate) use aft_subc::testing::views::subc::rich_ui::records::*;
            use cortexkit_role_tool_display::canonical_body;
            use cortexkit_role_tool_display::FieldKind;
            use serde_json::{json, Value};
            mod tests;
        }

        pub(crate) mod schema {
            use super::jcs_number::canonical_number_text;
            pub(crate) use aft_subc::testing::views::subc::rich_ui::schema::*;
            use serde_json::Value;
            mod tests;
        }

        pub(crate) mod session {
            use super::super::*;
            pub(crate) use aft_subc::testing::views::subc::rich_ui::session::*;

            mod tests;
        }

        #[cfg(unix)]
        pub(crate) mod session_reads {
            pub(crate) use aft_subc::testing::views::subc::rich_ui::session_reads::*;

            #[cfg(unix)]
            mod tests;
        }
    }

    pub(crate) mod root_maintenance {
        pub(crate) use aft_subc::testing::views::subc::root_maintenance::*;
    }

    pub(crate) mod root_presence {
        pub(crate) use aft_subc::testing::views::subc::root_presence::*;
    }

    pub(crate) mod root_reaping {
        pub(crate) use aft_subc::testing::views::subc::root_reaping::*;
    }

    pub(crate) mod route_state {
        pub(crate) use aft_subc::testing::views::subc::route_state::*;
    }

    pub(crate) mod route_trust {
        pub(crate) use aft_subc::testing::views::subc::route_trust::*;
    }

    pub(crate) mod task_scope_runtime {
        use super::*;
        pub(crate) use aft_subc::testing::views::subc::task_scope_runtime::*;
        mod display_hook_tests;
    }

    pub(crate) mod tool_provider {
        use super::manifest;
        use crate::bash_background::TaskIdentityAuth;

        pub(crate) use aft_subc::testing::views::subc::tool_provider::*;
        use cortexkit_role_tool_provider::call::SchemaPin;
        use cortexkit_role_tool_provider::{catalog::CatalogTool, errors};

        pub(crate) mod route_tests;

        pub(crate) mod versions {
            pub(crate) use aft_subc::testing::views::subc::tool_provider::versions::*;
        }
    }

    pub(crate) mod tool_views {
        use super::rich_ui::notices;
        use super::tool_provider::versions;
        pub(crate) use aft_subc::testing::views::subc::tool_views::*;
        use cortexkit_role_tool_provider::{
            call::{SchemaPin, ToolMajorPin},
            catalog::{CatalogTool, ToolVersion},
            views::ViewManifest,
        };

        use serde_json::Value;

        use std::collections::{BTreeMap, BTreeSet};

        mod bus_tests;
        pub(super) mod checker;
        mod revision_tests;
        mod tests;

        pub(crate) mod current {
            pub(crate) use aft_subc::testing::views::subc::tool_views::current::*;
        }
    }

    pub(crate) mod wire {
        pub(crate) use aft_subc::testing::views::subc::wire::*;
    }
}
