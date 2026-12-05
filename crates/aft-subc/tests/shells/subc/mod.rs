#![allow(unused_imports)] // The Unix-only and Windows cases share the route fixture imports.

use aft_base::config::Config;
use aft_base::protocol::{PushFrame, RawRequest, Response};
use aft_base::subc_fake;
use aft_engine::bash_background::notice_text as bash_notice_text;
use aft_engine::context::{App, AppContext, Executor, ProgressSender};
use aft_engine::executor::{JobCancellation, Lane, PreExecutionCancelOutcome};
use aft_engine::path_identity::ProjectRootId;
use aft_engine::sandbox_spawn::{AuthenticatedPrincipal, PrincipalTrust};
use aft_subc::subc::{
    run_subc_mode_for_test, SubcError, SubcLifecycleEvent, SubcTestLifecycleProbe,
};
use aft_subc::testing::shells_bash::{
    bash_elicitation_request_body, call_yield, drain, handle_bash_elicitation_reply,
    management_response_body, send_provider_error, step_order, write_frame_contiguous,
    ManagementIdentity, PendingBashAsk, PushBuffer, ReverseCorrKey, RootMeta, RouteDetachPolicy,
    SessionIdentities,
};
use aft_subc::testing::{
    access_grants, active_tool_call_is_registered, call_policy, cancel_active_tool_call,
    cancel_all_active_tool_calls, codemode, consent, control_flags, handle_tool_call,
    installed_routes, keepalive, persistence, readiness, remote_policy, route_key, run_module_loop,
    run_scope, scope_describe, secret_consent, speech_startup, standalone, tool_provider,
    wire::{self, build_tool_response_frame, WriterFrame, WriterSender},
    with_secret_identity_for_test, ActiveToolCall, ActiveToolCalls, BindTrust, DecodedFrame,
    DeferredResponseSender, DispatchFn, DispatchPathMetrics, ModuleLoopExit, PendingDeferredSetups,
    PersistentCancelSignal, QuiescedLsp, ReclaimedRoutes, RequestFrameMeta, RouteChannel,
    RouteIdentity, RouteIdentityData, HELLO_CORR,
};
use aft_tools::run_tool_call::{PhaseTrace, ToolCallContext, ToolCallOutcome, ToolCallResult};
use serde_json::{json, Value};
use std::{
    collections::{HashMap, HashSet, VecDeque},
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
        Arc, LazyLock, Mutex as StdMutex, OnceLock,
    },
    time::{Duration, Instant},
};
use subc_protocol::session::{ModuleControlCommand, ModuleControlRequest};
use subc_protocol::{
    ErrorBody, Flags, Frame, FrameType, Principal, Priority, RouteTarget, PROTOCOL_VERSION,
};
use subc_transport::{read_frame, write_frame};
use tokio::sync::{mpsc, oneshot, Notify};

mod bash {
    use super::*;
    use aft_engine::bash_background::TaskIdentityAuth;
    pub(super) use aft_subc::testing::shells_bash::bash::*;
    use aft_tools::commands::bash_orchestrate::{
        with_capture_warning, REMOTE_INPUT_CAPTURE_WARNING,
    };

    mod default_kill_tests;
    #[cfg(unix)]
    mod frame_loop_lock_tests;
    mod grant_path_tests;
    mod progress_lifetime_tests;
    mod run_permission_tests;
    #[cfg(unix)]
    mod run_tests;
    mod runon_refusal_log_tests;
    #[cfg(unix)]
    mod step_order_tests;
    mod suspend_deadline_tests;
}

#[cfg(unix)]
mod bash_grant_tests;
mod bash_selector_tests;

#[cfg(unix)]
mod push {
    use super::*;
    use aft_subc::testing::shells_bash::push::*;
    mod runner_head_background_tests;
}

mod scope_background_tasks;
mod shells;

mod stop_session {
    use super::*;
    pub(super) use aft_subc::testing::shells_bash::stop_session::*;
    mod tests;
}

mod consent_fixtures {
    pub(super) use aft_subc::testing::shell_fixture_arguments;
}

mod test_support {
    pub(super) use aft_subc::testing::shells_bash::{
        completion_task, push_frame_task_id, route_identity, route_identity_with_harness,
        route_identity_with_trust,
    };
    pub(super) use aft_subc::testing::test_root;

    pub(super) fn test_ctx() -> std::sync::Arc<crate::context::AppContext> {
        std::sync::Arc::new(crate::test_context(
            Box::new(crate::parser::TreeSitterProvider::new()),
            crate::config::Config::default(),
        ))
    }
}
