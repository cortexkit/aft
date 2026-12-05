use std::collections::{HashMap, HashSet, VecDeque};
use std::fmt;
use std::io;
use std::net::{IpAddr, SocketAddr};
use std::ops::Deref;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, LazyLock, Mutex as StdMutex, OnceLock};
use std::time::{Duration, Instant};

use crate::config::Config;
use crate::context::{App, AppContext, Executor, ProgressSender, RootHealthSnapshot};
use crate::executor::{JobCancellation, Lane, PreExecutionCancelOutcome};
use crate::fleet_status::{spawn_fleet_status_dial, FleetStatusClient};
use crate::protocol::{ProgressKind, PushFrame, RawRequest, Response};
use crate::response_finalize::{DispatchOutcome, PendingResponse};
use crate::run_tool_call::{
    finish_tool_call_response, prepare_tool_call, run_tool_call, strip_agent_preview_arg_owned,
    PhaseTrace, ToolCallContext, ToolCallOutcome, ToolCallResult,
};
use crate::sandbox_spawn::{AuthenticatedPrincipal, PrincipalTrust};
use aft_base::log_ctx;
use aft_base::subc_fake;
use aft_engine::bash_background::registry::RouteDeliverySessions;
use aft_engine::path_identity::ProjectRootId;
use aft_engine::runtime_drain;
use aft_subc::subc::run_subc_mode;
use aft_subc::subc::{manifest, SubcError, SubcLifecycleEvent, SubcTestLifecycleProbe};
use aft_subc::subc::{run_subc_mode_for_test, run_subc_mode_for_test_with_lifecycle_probe};
use aft_subc::testing::frame_loop::a0_egress::*;
use aft_subc::testing::frame_loop::health::{
    build_health_report, warn_slow_pending_binds, HealthRollupCache,
};
use aft_subc::testing::frame_loop::push::{BgSubsBySession, BgWakePending};
use aft_subc::testing::frame_loop::queued_call::AdmissionWait;
use aft_subc::testing::frame_loop::root_presence::{RootPresence, RootPresenceProbe};
use aft_subc::testing::frame_loop::root_quiesce::{
    quiesce_connection_roots, quiesce_unbound_root, submit_ignore_rule_load,
};
use aft_subc::testing::frame_loop::route_delivery::sync_bg_live_delivery_sessions;
use aft_subc::testing::frame_loop::wire::*;
use aft_subc::testing::frame_loop::*;
use aft_subc::testing::installed_routes::insert_route_channel;
use aft_subc::testing::{
    active_tool_call_is_registered, cancel_active_tool_call, cancel_all_active_tool_calls,
    control_flags, handle_tool_call, principal_id, route_key, ActiveToolCall, ActiveToolCalls,
    BindTrust, DecodedFrame, DeferredResponseSender, DispatchFn, DispatchPathMetrics,
    ModuleLoopExit, PendingDeferredSetups, PersistentCancelSignal, QuiescedLsp, ReclaimedRoutes,
    RequestFrameMeta, RouteChannel, RouteIdentity, RouteIdentityData, HELLO_CORR,
};
use serde_json::{json, Value};
use subc_protocol::manifest::*;
use subc_protocol::session::*;
use subc_protocol::{
    ErrorBody, Flags, Frame, FrameType, ModuleHelloAckBody, ModuleHelloBody, Principal, Priority,
    RouteTarget, MAX_FRAME_BODY_LEN, PROTOCOL_VERSION,
};
use subc_transport::{authenticate_client, connection_file, read_frame, write_frame};
use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::sync::{mpsc, oneshot, Notify};
use tokio::task::JoinHandle;

use aft_subc::testing::{
    self as consent_fixtures, access_grants, call_policy, codemode, consent, permissions,
    persistence, readiness, remote_policy, standalone, stop_session,
};

#[path = "../../../../aft/tests/helpers/fake_lsp.rs"]
mod fake_lsp;
#[allow(dead_code)]
#[path = "../../../src/subc/test_support.rs"]
mod test_support;

mod active_calls_tests;
mod attach_tests;
mod bind_ack_fixup_tests;
mod bind_capacity_tests;
mod connection_close_tests;
mod deferred_responses_tests;
#[cfg(unix)]
mod deleted_root_reclaim_tests;
mod edge_lifecycle_tests;
mod idle_reap_frame_loop_tests;
mod idle_root_retention_tests;
mod ledger_lane_tests;
mod pong_priority_tests;
mod prepared_bind_tests;
mod root_maintenance_tests;
mod root_reaping_tests;
mod route_bind_error_code_tests;
mod route_bind_tests;
mod route_state_tests;
mod route_trust_tests;
mod standing_loop_tests;
mod terminal_lifecycle_tests;
mod writer_setup_tests;

mod bash {
    use super::*;
    pub(super) use aft_subc::testing::{bash::*, frame_loop::bash::*};
    #[cfg(unix)]
    mod keepalive_wait_tests;
}
mod drain {
    use super::*;
    pub(super) use aft_subc::testing::{drain::*, frame_loop::drain::*};
    use std::{collections::BTreeMap, sync::atomic::AtomicU8};
    mod tests;
}
mod installed_routes {
    use super::*;
    pub(super) use aft_subc::testing::{frame_loop::installed_routes::*, installed_routes::*};
    mod tests;
}
use installed_routes::{
    remove_root_channel, remove_route_channel, RootChannels, RouteBindCompletion,
};
mod keepalive {
    use super::*;
    use crate::tool_progress::Progress;
    pub(super) use aft_subc::testing::{frame_loop::keepalive::*, keepalive::*};
    mod tests;
}
mod lower_hooks {
    use super::*;
    pub(super) use aft_subc::testing::frame_loop::lower_hooks::*;
    mod call_ledger_recovery_tests;
}
mod root_quiesce {
    use super::*;
    pub(super) use aft_subc::testing::frame_loop::root_quiesce::*;
    mod tests;
}
mod route_census {
    use super::*;
    pub(super) use aft_subc::testing::frame_loop::route_census::*;
    use std::collections::BTreeMap;
    use subc_protocol::scope::ScopeStamp;
    mod tests;
}
mod run_scope {
    use super::*;
    pub(super) use aft_subc::testing::{frame_loop::run_scope::*, run_scope::*};
    mod budget_wait_tests;
    mod lifetime_tests;
    mod tests;
}
mod scope_background_tasks {
    use super::*;
    use crate::bash_background::scoped_tasks::{Running, Selector};
    use aft_engine::test_bridge::bash_remote::{remote_running, running, COMMAND_BYTES};
    pub(super) use aft_subc::testing::frame_loop::scope_background_tasks::*;
    mod tests;
}
mod scope_describe {
    use super::*;
    use aft_subc::testing::frame_loop::scope_describe::{
        indexed_scopes::IndexedScopes, scope_routes::RoutedScopes,
    };
    pub(super) use aft_subc::testing::{frame_loop::scope_describe::*, scope_describe::*};
    use subc_protocol::scope::ScopeStamp;

    mod indexed_scopes {
        use super::*;
        use aft_subc::testing::frame_loop::scope_describe::indexed_scopes::*;
        mod tests;
    }
    mod remote {
        use super::*;
        pub(in crate::subc) use aft_subc::testing::frame_loop::scope_describe::remote::*;
        mod tests;
    }
    mod scope_routes {
        use super::*;
        use aft_subc::testing::frame_loop::scope_describe::scope_routes::*;
        mod tests;
    }
    #[cfg(unix)]
    mod speech_fanout_tests;
    mod tests;
    mod watch_tests;
}
mod tool_provider {
    use super::*;
    use crate::bash_background::TaskIdentityAuth;
    pub(super) use aft_subc::testing::{frame_loop::tool_provider::*, tool_provider::*};
    use cortexkit_role_tool_provider::errors;
    use std::{collections::BTreeMap, sync::Mutex};
    mod ledger_edge_tests;
    mod ledger_terminal_tests;
}
