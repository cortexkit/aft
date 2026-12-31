//! subc daemon attach — transport edge.
//!
//! When AFT is launched as `aft --subc <connection-file>`, it does NOT run the
//! standalone NDJSON-over-stdin loop. Instead it connects to a running subc
//! daemon over loopback TCP, authenticates with the pre-envelope HMAC handshake
//! (`subc-transport`), then speaks the subc frame protocol (`subc-protocol`):
//! ModuleHello → HelloAck (register provider capabilities), then a channel-0
//! control loop (Ping/Pong, RouteBind) plus tool and management route calls.
//!
//! Concurrency: subc routes tool calls through the executor. The tokio
//! edge never dispatches against `AppContext` inline; per-actor executor lanes
//! own the reader/mutator epoch, while a writer task serializes outbound frames.

pub(crate) mod tool_views;

use std::collections::{HashMap, HashSet, VecDeque};
use std::fmt;
use std::io;
use std::net::{IpAddr, SocketAddr};
use std::ops::Deref;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, LazyLock, Mutex as StdMutex, OnceLock};
use std::time::{Duration, Instant};

use serde::Deserialize;
use serde_json::{json, Value};

use crate::config::Config;
use crate::context::Executor;
use crate::context::{App, AppContext, ProgressSender, RootHealthSnapshot};
use crate::executor::{JobCancellation, Lane, PreExecutionCancelOutcome};
use crate::log_ctx;
use crate::path_identity::ProjectRootId;
use crate::protocol::{ProgressKind, PushFrame, RawRequest, Response};
use crate::response_finalize::{DispatchOutcome, PendingResponse};
use crate::run_tool_call::{
    finish_tool_call_response, prepare_tool_call, run_tool_call, strip_agent_preview_arg_owned,
    PhaseTrace, ToolCallContext, ToolCallOutcome, ToolCallResult,
};
use crate::runtime_drain;
use crate::sandbox_spawn::{AuthenticatedPrincipal, PrincipalTrust};

use subc_protocol::manifest::{
    Bindings, Concurrency, ConsumerRole, IdentityBinding, IdentityScope, ManagementOperation,
    ManagementOperationKind, ModuleManifest, ProviderRole, StorageBinding, StorageKind,
    StorageScope, Tool, TrustTier,
};
use subc_protocol::session::{
    HealthReport, HealthStatus, ModuleControlCommand, ModuleControlRequest, ModuleControlResponse,
    MODULE_CONTROL_OP_HEALTH_CHECK,
};
use subc_protocol::{
    ErrorBody, Flags, Frame, FrameType, ModuleHelloAckBody, ModuleHelloBody, Principal, Priority,
    RouteTarget, MAX_FRAME_BODY_LEN, PROTOCOL_VERSION,
};
#[cfg(test)]
use subc_transport::read_frame;
use subc_transport::{authenticate_client, connection_file, write_frame};
use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::sync::{mpsc, oneshot, Notify};
use tokio::task::JoinHandle;

mod a0_egress;
mod access_grants;
#[cfg(test)]
mod bind_ack_fixup_tests;
#[cfg(test)]
mod bind_capacity_tests;
use a0_egress::{A0Egress, ControlCompletion};
pub(crate) mod awaited_work;
mod bash;
mod bind_candidates;
mod bind_log;
mod bind_reply;
use bind_reply::*;
mod call_policy;
pub(crate) mod call_yield;
mod carrier_read_only;
mod held_release;
pub(crate) mod lower_hooks;
mod service_requirements;
mod stop_session;
use stop_session::{cancel_active_tool_call, end_withdrawn_bash_ask};
#[cfg(test)]
mod straddling_tests;
#[cfg(test)]
use aft_base::subc_fake;
pub use lower_hooks::register_tool_callbacks;
#[cfg(test)]
mod tool_result_tests;
// The grant tests run real shell commands, which need a POSIX shell.
#[cfg(all(test, unix))]
mod bash_grant_tests;
#[cfg(test)]
mod bash_selector_tests;
pub(crate) mod card_words;
mod codemode;
mod codemode_owners;
mod consent;
pub(crate) use consent::person_stop;
#[cfg(all(test, unix))]
mod consent_withdraw_wire_tests;
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub mod program_door_cards;
#[cfg(test)]
pub(crate) fn build_manifest_for_test() -> subc_protocol::manifest::ModuleManifest {
    manifest::build_manifest_for_host(true)
}
#[cfg(test)]
pub(crate) use consent::presence::CapabilityFuture;
pub(crate) use consent::{
    ConsentBackoff, ConsentCall, ConsentError, ConsentFuture, ConsentTransport,
};
#[cfg(test)]
pub(crate) use secret_consent::install_subc_transport as install_secret_transport;
#[cfg(any(test, feature = "test-hooks"))]
mod consent_fixtures;
mod deferred_reply;
#[cfg(test)]
use deferred_reply::deliver_resolved_subc_response;
#[cfg(all(test, unix))]
mod deleted_root_reclaim_tests;
mod diagnostics_findings;
// The secret vault seam and its consent adapter. They read ragged route
// fields, so they live under `subc` rather than the public `secret` types.
mod drain;
#[cfg(test)]
mod edge_lifecycle_tests;
mod flow_read;
mod fork_call;
mod gh_shim_session;
use gh_shim_session::speech_launch_seed;
mod app_causes;
mod health;
pub use health::causes::{cause_list, database_damaged, index_from_newer_version, low_disk_space};
mod installed_routes;
mod memory_owners;
#[cfg(test)]
use installed_routes::{insert_route_channel, remove_root_channel};
use installed_routes::{
    register_actor_for_bind, remove_route_channel, RootChannels, RouteIdentity,
};
mod management;
mod project_folder;
use management::{ManagementIdentity, ManagementRouteLifetime};
mod metadata_route;
mod remote_calls;
use metadata_route::{handle_metadata_route_request, log_management_refusal};
use project_folder::{project_folder_refusal, resolve_project_folder, PROJECT_REQUIRED_CODE};
pub(crate) mod held_task_recovery;
#[cfg(test)]
mod idle_reap_frame_loop_tests;
#[cfg(test)]
mod idle_root_retention_tests;
#[cfg(test)]
mod ledger_lane_tests;
mod perf_sweep;
mod root_quiesce;
mod route_census;
mod route_delivery;
use crate::bash_background::registry::RouteDeliverySessions;
use root_quiesce::{
    quiesce_connection_roots, quiesce_unbound_root, submit_ignore_rule_load, QuiescedLsp,
};
#[cfg(test)]
use route_delivery::sync_all_callgraph_refresh_policies as sync_bg_live_delivery_sessions;
mod secret_consent;
pub(crate) use secret_consent::{
    desktop_choice, SealedTextConsent, SealedTextConsentContext, SealedTextConsentError,
};
mod settings;
mod shell_scan;

#[cfg(test)]
mod views_idle_checkout_tests;
#[cfg(all(test, unix))]
pub(crate) use secret_consent::with_secret_bound_identity_for_test;
#[cfg(test)]
pub(crate) use secret_consent::with_secret_identity_for_test;
mod standalone;
#[doc(hidden)]
pub use self::health::SubcTestHealthRollupProbe;
use aft_engine::bash_background::notice_text as bash_notice_text;
mod keepalive;
mod lifecycle_probe;
pub use lifecycle_probe::run_subc_mode_for_test_with_lifecycle_probe;
pub mod manifest;
mod page_collect;
mod permissions;
mod persistence;
#[cfg(test)]
mod prepared_bind_tests;
mod project_folders;
mod push;
mod queued_call;
use queued_call::AdmissionWait;
mod harness_display_wire;
mod readiness;
mod remote_builds_presence;
mod remote_policy;
pub(crate) mod result_body;
mod retained_result;
pub(crate) mod rich_ui;
mod run_scope;
pub(crate) mod runner_notices;

#[cfg(feature = "test-runner-notice-fixtures")]
#[doc(hidden)]
pub use runner_notices::RunnerNoticeRecoveryForTest;

/// Exercise the production notice consumer from a supervised test module.
#[cfg(feature = "test-runner-notice-fixtures")]
#[doc(hidden)]
pub async fn runner_notice_transport_for_test(
    connection: &Path,
    session: &str,
    scope: subc_protocol::scope::ScopeSelector,
) -> serde_json::Value {
    runner_notices::transport_for_test(connection, session, scope).await
}
mod index_upkeep;
pub(crate) mod scope_background_tasks;
mod scope_describe;
pub(crate) mod scope_watch;
mod shells;
mod speech_startup;
#[cfg(test)]
mod stack_budget_tests;
pub(crate) mod watch_delivery;
#[cfg(all(test, unix))]
pub(crate) use scope_describe::confirm_secret_rebind_for_test;
mod reader;
#[cfg(test)]
mod scope_workdir_tests;
mod stall_watchdog;
mod standing;
mod step_order;
mod tool_definitions;
mod tool_provider;
mod wire;
mod work_step;
use self::reader::spawn_reader_task;

#[cfg(test)]
use self::health::build_health_report;
use self::health::{
    route_bind_deadline_refusal, warn_slow_pending_binds, warn_slow_running_interactive_jobs,
    DeferredBashWaitGuard, DispatchPathMetrics, HealthRollupCache, HealthRollupWorker,
    ReapBlockerCensus, ResponseTaskGuard, UnboundRetention,
};
use self::manifest::{
    build_manifest_without, command_lane, control_flags, control_ops, is_bash_family_tool,
    is_subc_agent_core_tool,
};
pub use self::wire::SubcError;

/// Whether a name passes the bound route's tool gate, apart from route policy.
pub fn is_tool_call_admitted_for_test(name: &str) -> bool {
    manifest::is_subc_agent_core_tool(name)
}

/// Base definition names before any host or session filters are applied.
#[cfg(feature = "test-hooks")]
#[doc(hidden)]
pub fn base_tool_definition_names_for_test() -> impl Iterator<Item = &'static str> {
    tool_definitions::base_names()
}

use self::wire::{
    build_error_frame, build_error_frame_with_detail, build_goodbye_frame,
    build_tool_response_frame, build_tool_response_frame_with_limit, decrement_counted_channel,
    response_is_fatal_panic, response_message, send_counted_channel, send_frame,
    send_reliable_writer_frame, send_traced_tool_response_frame, ToolResponseWriteTrace,
    WriterFrame, WriterSender,
};

mod detached_replay;
use detached_replay::{PushBuffer, SessionIdentities};

use push::{BgSubsBySession, BgWakePending};

mod root_presence;
use root_presence::{RootPresence, RootPresenceProbe};

/// Reap orphaned LSP children (a deleted cwd, a reclaimed root, no live
/// client) on a background thread, at most one pass at a time. The pass reads
/// each child's cwd from the kernel, stats reclaim markers and signals process
/// groups; `killpg` has been seen to sit in the kernel for over a minute, so
/// none of it runs on the frame loop.
mod maintenance_probes;

use installed_routes::{
    process_route_bind_completion, start_post_ack_configure_services, RouteBindCompletion,
};

#[path = "task_scope_runtime.rs"]
mod task_scope_runtime;
use task_scope_runtime::{heap_module_future, run_subc_mode_inner, run_subc_mode_with_probe};
#[cfg(test)]
use task_scope_runtime::{run_module_loop, with_module_runtime_stack, MODULE_RUNTIME_STACK_BYTES};
pub use task_scope_runtime::{run_subc_mode, run_subc_mode_with_registration};
pub(crate) mod registration;
pub use registration::AdoptedRegistration;

mod management_wait;

#[cfg(test)]
use crate::fake_lsp_test_helper as fake_lsp;

mod active_calls;
#[cfg(test)]
mod active_calls_tests;
#[cfg(test)]
mod admission_mechanism_tests;
#[cfg(test)]
mod attach_tests;
mod bash_elicitation;
#[cfg(test)]
mod compile_fence_tests;
#[cfg(test)]
mod connection_close_tests;
mod daemon_attach;
mod deferred_responses;
#[cfg(test)]
mod deferred_responses_tests;
mod frame_loop;
mod management_dispatch;
#[cfg(test)]
mod management_dispatch_tests;
mod personal_permissions;
mod personal_read_rules;
#[cfg(test)]
mod pong_priority_tests;
mod push_subscriptions;
mod request_decode;
mod result_recovery;
mod root_maintenance;
#[cfg(test)]
mod root_maintenance_tests;
mod root_reaping;
#[cfg(test)]
mod root_reaping_tests;
mod route_bind;
#[cfg(test)]
mod route_bind_error_code_tests;
#[cfg(test)]
mod route_bind_tests;
#[cfg(test)]
mod route_retirement_tests;
mod route_state;
#[cfg(test)]
mod route_state_tests;
#[cfg(any(test, feature = "test-hooks"))]
mod route_test_fixtures;
#[cfg(any(test, feature = "test-hooks"))]
pub use route_test_fixtures::{stamp_bind_project_for_test, stamp_bind_workdir_for_test};
mod route_trust;
#[cfg(test)]
mod route_trust_tests;
mod shutdown;
#[cfg(test)]
mod standing_loop_tests;
#[cfg(test)]
mod terminal_lifecycle_tests;
#[cfg(test)]
pub(crate) mod test_support;
#[cfg(feature = "test-hooks")]
pub(crate) mod testing;
mod tool_dispatch;
mod writer;
#[cfg(test)]
mod writer_setup_tests;

use active_calls::*;
use bash_elicitation::*;
use daemon_attach::*;
pub use daemon_attach::{
    run_subc_mode_for_test, run_subc_mode_for_test_with_health_rollup_probe,
    run_subc_mode_for_test_with_response_body_limit, DispatchFn,
};
use deferred_responses::*;
use frame_loop::*;
pub use lifecycle_probe::SubcLifecycleEvent;
pub use lifecycle_probe::SubcTestLifecycleProbe;
use management_dispatch::*;
use push_subscriptions::*;
use request_decode::*;
pub(crate) use result_recovery::project_held_ledger_result;
pub(crate) use result_recovery::recovered_bash_frame;
use root_maintenance::*;
use root_reaping::*;
use route_bind::*;
use route_state::*;
pub(super) use route_trust::trust_for_bind;
#[cfg(test)]
pub(super) use route_trust::trust_for_principal;
pub use route_trust::BindTrust;
use route_trust::*;
pub use shutdown::exit_elapsed;
pub use shutdown::exit_log_flush_wait;
pub use shutdown::exit_tail_remaining;
pub use shutdown::EXIT_TAIL_BUDGET;
use shutdown::*;
use tool_dispatch::*;
use writer::*;
