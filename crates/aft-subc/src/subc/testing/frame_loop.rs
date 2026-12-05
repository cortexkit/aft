//! Frame-loop, route, scope, and call-ledger fixtures.

pub use super::super::active_calls::{
    apply_route_work_disposition, claim_active_tool_call, finish_active_tool_call,
    submit_active_tool_call, RouteDetachPolicy, RouteWorkDisposition,
};
pub mod bash {
    pub use super::super::super::bash::{BashDeferredCompletion, RouteBashCancel};
}
pub use super::super::bash_elicitation::{PendingBashAsk, ReverseCorrKey};
pub use super::super::bind_reply::send_cached_health_response;
pub use super::super::consent::held_frame;
pub mod a0_egress {
    pub use super::super::super::a0_egress::{A0Egress, ControlCompletion, BIND_BUSY_MESSAGE};
}
pub use super::super::daemon_attach::{
    classify_attach_error, connect_and_authenticate_with_policy, AttachErrorClass,
    AttachRetryPolicy, AUTH_DEADLINE,
};
pub use super::super::deferred_reply::deliver_resolved_subc_response;
pub use super::super::deferred_responses::{
    PendingDeferredSetupGuard, PendingSubcResponse, PendingSubcResponses,
};
pub use super::super::detached_replay::{PushBuffer, SessionIdentities};
pub mod drain {
    pub use super::super::super::drain::{
        connection_end_line, held_request_census, BashHoldPhase, HeldBashCalls, HeldRequestCensus,
        DRAIN_PHASE_DEADLINE, DRAIN_PHASE_RELEASED, DRAIN_PHASE_START, MODULE_DRAINING_ERROR_CODE,
    };
}
pub use super::super::frame_loop::{
    classify_connection_end, run_module_loop_with_task_scopes, DRAIN_TICK_PERIOD,
    RELIABLE_PUSH_DRAIN_BUDGET,
};
pub mod health {
    pub use super::super::super::health::{
        build_health_report, pending_bind_breadcrumb, take_bg_observability_logs_for_test,
        warn_slow_pending_binds, with_route_ownership_summary, HealthRollupCache,
    };
}
pub mod installed_routes {
    pub use super::super::super::installed_routes::{
        clear_installed_routes, insert_route_channel_with_actor, remove_root_channel,
        remove_route_channel, RootChannels, RouteBindCompletion,
    };
}
pub mod keepalive {
    pub use super::super::super::keepalive::{channel, job, CLOCKS, NEXT};
}
pub mod lifecycle {
    use super::super::super::SubcTestLifecycleProbe;

    pub fn reliable_push_batch_drained(probe: &SubcTestLifecycleProbe, processed: usize) {
        probe.reliable_push_batch_drained(processed);
    }

    pub fn route_bind_completion_queued(probe: &SubcTestLifecycleProbe, corr: u64) {
        probe.route_bind_completion_queued(corr);
    }

    pub fn route_bind_ack_queued(probe: &SubcTestLifecycleProbe, corr: u64) {
        probe.route_bind_ack_queued(corr);
    }
}
pub mod lower_hooks {
    pub use super::super::super::lower_hooks::register;
}
pub use super::super::management_dispatch::{management_response_body, submit_provider_read};
pub mod push {
    pub use super::super::super::push::{
        arm_bg_wake, BgSubsBySession, BgWakePending, BgWakeState, ReliableIngress, ReplayKey,
    };
}
pub use super::super::push_subscriptions::{BgSub, PushSenders, RetryBuffer};
pub mod queued_call {
    pub use super::super::super::queued_call::{cancelled_frame, AdmissionWait};
}
pub use super::super::reader::spawn_reader_task;
pub use super::super::root_maintenance::{
    due_maintenance_jobs, due_maintenance_jobs_with_tail_limits, note_maintenance_completion,
    record_bg_runtime_from_snapshots, run_configure_tail_maintenance,
    should_requiesce_after_maintenance, submit_identity_replay_bind, submit_maintenance_job,
    ConfigureTailLimits, MaintenanceDrainKind, RootMeta, CONFIGURE_TAIL_ADMISSIONS_PER_TICK,
    CONFIGURE_TAIL_CONCURRENCY, INITIAL_MAINTENANCE_JOB_COUNT, MAINTENANCE_SUBMIT_BUDGET,
};
pub mod root_presence {
    pub use super::super::super::root_presence::{Observation, RootPresence, RootPresenceProbe};
}
pub mod root_quiesce {
    pub use super::super::super::root_quiesce::{
        quiesce_connection_roots, quiesce_unbound_root, settle_goodbye_quiesces,
        submit_ignore_rule_load, GOODBYE_QUIESCE_GRACE,
    };
}
pub use super::super::root_reaping::{
    pressure_relief_label, process_has_been_idle, purge_deleted_root_residents,
    reap_idle_lsp_servers, reap_idle_roots, reap_idle_roots_with_presence, IdleReapOutcome,
    IDLE_ROOT_TTL, RECLAIM_KILL_RETRY,
};
pub use super::super::route_bind::{
    expire_overdue_route_binds, handle_control_request, handle_route_bind_completion,
    install_bash_compressor, queue_post_bind_configure_and_completion_maintenance,
    route_bind_error_code_for_configure_response, start_post_ack_database_open, PendingBind,
    DAEMON_BIND_RELAY_TIMEOUT, DISPATCH_PATH_BIND_WARN_AFTER, ROUTE_BIND_DEADLINE,
};
pub mod route_census {
    pub use super::super::super::route_census::{
        note_tool_call, snapshot, RouteActivity, Snapshot, DESCRIPTION_LIMIT, PRINCIPAL_LIMIT,
        ROOT_LIMIT, ROUTE_LIMIT,
    };
}
pub use super::super::route_state::{
    ingress_route_should_be_processed, route_removal_will_quiesce_root,
    should_quiesce_removed_root, teardown_installed_route,
};
pub use super::super::route_trust::{
    bind_trust_sandbox_trust, trust_for_bind, trust_for_principal,
};

pub fn bind_trust_label(trust: super::BindTrust) -> &'static str {
    trust.label()
}

pub fn bind_trust_allows_bash_observation(trust: super::BindTrust) -> bool {
    trust.allows_bash_observation()
}
pub mod route_delivery {
    pub use super::super::super::route_delivery::sync_all_callgraph_refresh_policies as sync_bg_live_delivery_sessions;
}
pub mod run_scope {
    pub use super::super::super::run_scope::RunBudget;
}
pub mod scope_background_tasks {
    pub use super::super::super::scope_background_tasks::{
        answer, authorize, entries, expected_roots, next_entry, registry_snapshot, scan_saved,
        scan_sessions, spawn, Expected, Metrics, Observation, Params, Reply, INCOMPLETE_REASONS,
        OPERATION, SCOPED_TASKS_SQL, WALK_LIMIT,
    };
}
pub mod scope_describe {
    pub use super::super::super::scope_describe::{
        describe_answer_ends_scope, describe_timeout, finish_confirmed_end,
        finish_confirmed_end_with, finish_fenced_notice, poll_interval, revoke,
        start_with_scope_source, start_with_scope_source_and_notifier,
        start_with_scope_source_impl, timing, work_scopes, CompletedEnds, EndedScope,
        ScopeDescribes, ScopeRevokeResult, TestGrantSweep, COMPLETED_END_CAP, COMPLETED_END_TTL,
    };
    pub mod remote {
        pub use super::super::super::super::scope_describe::remote::{
            pairing, selector, test_answer, test_tracker,
        };
    }
    pub mod scope_routes {
        pub use super::super::super::super::scope_describe::scope_routes::RoutedScopes;
    }
    pub mod indexed_scopes {
        pub use super::super::super::super::scope_describe::indexed_scopes::IndexedScopes;
    }
}
pub mod scope_watch {
    pub use super::super::super::scope_watch::{
        Inventory, Verifications, Watches, BACKSTOP, DEBOUNCE, VERIFY_INTERVAL,
    };
    pub use super::super::scope_watch::{Coverage, Key, Source};
    pub use aft_base::scope_watch_events::changed;
}
pub mod speech_startup {
    pub use super::super::super::speech_startup::{readiness, Readiness};
}
pub use super::super::shutdown::{
    close_daemon_connection, module_loop_exit_result, note_fatal_panic_response, DAEMON_CLOSE_WAIT,
};
pub mod stall_watchdog {
    pub use super::super::super::stall_watchdog::{FrameLoopTestHooks, StallWatchdogConfig};
}
pub mod standing {
    pub use super::super::super::standing::StandingActor;
}
pub use super::super::task_scope_runtime::{
    heap_module_future, run_module_loop_with_frame_hooks as run_module_loop, run_subc_mode_inner,
    with_module_runtime_stack, MODULE_RUNTIME_STACK_BYTES,
};
pub mod tool_provider {
    pub use super::super::super::tool_provider::{
        kill_withdrawn_call, ledger_refusal_result, prepare_admission, AdmissionHandoffGate,
        LedgerCall, LedgerWait, WithdrawKill, KEYED_COPY_BYTES, PROXY_BODY_PARSES,
        TEST_ADMISSION_HANDOFF,
    };
}
pub mod wire {
    pub use super::super::super::wire::{
        build_error_frame, build_goodbye_frame, build_tool_response_frame, send_counted_channel,
        send_frame, send_reliable_writer_frame, send_traced_tool_response_frame,
        ToolResponseWriteTrace, WriterFrame, WriterSender,
    };
    pub use super::super::wire::ToolResponsePolicy;
}
pub use super::super::writer::{
    finish_writer_task, spawn_writer_task, write_frame_contiguous, WRITER_QUEUE_CAPACITY,
};
