//! Re-exports for the external test harnesses. The implementation modules
//! remain private to the crate.

pub use super::active_calls::{
    active_tool_call_is_registered, cancel_all_active_tool_calls, ActiveToolCall, ActiveToolCalls,
    PersistentCancelSignal, RequestFrameMeta,
};
pub use super::bash_elicitation::BASH_ELICITATION_CREATE_METHOD;
pub use super::consent_fixtures::shell_fixture_arguments;
pub use super::daemon_attach::{DispatchFn, HELLO_CORR};
pub use super::deferred_responses::{DeferredResponseSender, PendingDeferredSetups};
pub use super::health::DispatchPathMetrics;
pub use super::installed_routes::RouteIdentity;
pub use super::request_decode::DecodedFrame;
pub use super::root_quiesce::QuiescedLsp;
pub use super::root_reaping::ReclaimedRoutes;
pub use super::route_state::{route_key, RouteChannel, RouteIdentityData};
pub use super::route_trust::principal_id;
pub use super::shutdown::ModuleLoopExit;
pub use super::stop_session::cancel_active_tool_call;
pub use super::task_scope_runtime::{run_module_loop, MODULE_RUNTIME_STACK_BYTES};
pub use super::tool_dispatch::handle_tool_call;
pub use super::BindTrust;
pub use aft_engine::sandbox_spawn::{AuthenticatedPrincipal, PrincipalTrust};

pub fn control_flags() -> subc_protocol::Flags {
    super::manifest::control_flags()
}

pub mod consent {
    #[cfg(unix)]
    pub use super::super::consent::test_hooks::FinishGateOverride;
    pub use super::super::consent::test_hooks::{
        SETTLED_DEADLINE_ENABLED, SETTLED_DEADLINE_WAITING, SETTLED_GROUP_RETENTION_ENABLED,
        SETTLED_JOIN_ENABLED, SETTLED_WAITER_JOINED, SETTLED_WAIT_OVERRIDE_MS,
    };
    pub use super::super::consent::{
        advertised_scope, apply_allow, args_hash, declared_hold_budget, decode_elicitation_id,
        decode_record, decode_result, encode, hold, hold_budget, install_test_transport,
        log_consent, log_covered_withdrawn, macos_permissions, macos_request_params,
        note_route_closed, open_prepared, pattern, pending_answer, prepare, reattach,
        refused_answer, request_params, run_with_consent, scope_before_db, scope_reason, selector,
        set_hold_budget_for_test, transport, with_db, with_db_handle,
        withdraw_macos_permission_cards, Applied, ConsentCall, ConsentError, ConsentEvent,
        ConsentFuture, ConsentReceipt, ConsentRouteKey, ConsentTransport, HeldCall, Hold,
        ParkedAsk, Prep, Prepared, RouteHold, RunPermissionBudget, Settlement, SettlementOwner,
        SubcConsentTransport, TestTransportGuard, ACCESS_RETRY_MESSAGE, ACCESS_TIMEOUT,
        CONSENT_TEST_LOCK, HELD, LIVE_COVERABLE, READ_FILE_SCOPE_REASON, REATTACHED, RERUN_MARGIN,
        UNARY_TIMEOUT, WRITE_TREE_SCOPE_REASON,
    };

    pub mod presence {
        pub use super::super::super::consent::presence::{
            required, CapabilityFuture, ANSWER_REFUSAL, FILING_REFUSAL,
        };
    }

    pub mod answers {
        pub use super::super::super::consent::answers::remember_open;
    }

    pub mod expiry {
        pub use super::super::super::consent::expiry::{start, touch, Sweep, SweepTime, IDLE_MS};
    }

    pub mod sandbox_escape {
        #[cfg(unix)]
        pub use super::super::super::consent::sandbox_escape::decode_answer;
        pub use super::super::super::consent::sandbox_escape::{
            complete, decode_elicitation_id, decode_record, dispatch_with_setting,
            preflight_response, prepare, refused_answer, request_params, requested_permission,
            AnswerRecord, CardFields, CardRequest,
        };

        pub fn model_only_reply(identity: &crate::subc::RouteIdentity) -> bool {
            identity.reply_policy().model_only
        }

        pub mod head_route {
            pub use super::super::super::super::consent::sandbox_escape::head_route::{
                install_test_wire, observe_catalog, HeadReply, HeadRoute, HeadWire, WireFailure,
                CAPABILITY,
            };
        }
    }
}

pub mod secret_consent {
    pub use super::super::secret_consent::{
        call_scopes, consent_unavailable, decode_secret_elicitation, decode_secret_record,
        file_secret_consent, install_subc_transport, use_current_secret_label, use_label_for_fetch,
        withdraw_secret_consent, LaunchDecision, SecretConsentFiling, SecretIdentityGuard,
        SubcSecretConsent, SECRET_AWAIT_CAP, SECRET_PENDING_BACKOFF,
    };
}

pub use super::secret_consent::with_secret_identity_for_test;

pub mod access_grants {
    pub use super::super::access_grants::{
        alfonso, alfonso_worker, answer_source, ask_route, catalog, head_default_allows,
        head_scope, launch_key, operation, policy_for_scope, policy_scope_key, policy_snapshot,
        register, restore_launch, restore_launch_before, rust_analyzer_session,
        scope_grants_denial, scope_key, validate,
    };

    pub fn ask_route_for_call(
        identity: &crate::subc::RouteIdentity,
        tool: &str,
        arguments: &serde_json::Value,
    ) -> aft_engine::access_policy::AskRoute {
        super::super::access_grants::ask_route_for_call(identity, tool, arguments)
    }

    pub mod unlocked_hook {
        pub use super::super::super::access_grants::unlocked_hook::{install, Installed, Point};
    }

    pub mod sweep {
        #[cfg(unix)]
        pub use super::super::super::access_grants::sweep::tick_covered;
        pub use super::super::super::access_grants::sweep::{
            report, stamp, tick, tick_page, tick_unwatched, Db, Paging, Protected, Stats,
            UnendedPace, PER_TICK, UNENDED_WARM_UP,
        };
    }
}

pub mod codemode {
    pub use super::super::codemode::{admit, Admission, EffectiveSavedPolicy, RunKind, RunOwner};
}

pub mod call_policy {
    pub use super::super::call_policy::with_tool_call_policy;
}

pub mod drain {
    pub use super::super::drain::{BashCallClaim, ModuleDrainWindow};
}

pub mod installed_routes {
    pub use super::super::installed_routes::insert_route_channel;
}

pub mod keepalive {
    #[cfg(unix)]
    pub use super::super::keepalive::TestClock;
}

pub mod permissions {
    #[cfg(unix)]
    pub use super::super::permissions::{answer, apply_revoke, RevokedGrant};
    pub use super::super::permissions::{home_folders, list, stop_folder_tasks_in};

    #[cfg(unix)]
    pub fn admit_from_cingulate(
        body: &serde_json::Value,
    ) -> Result<super::super::permissions::Request, subc_protocol::ErrorBody> {
        let identity = super::super::ManagementIdentity {
            principal: Some(subc_protocol::Principal::Reserved {
                module_id: "cingulate".into(),
            }),
            ..Default::default()
        };
        super::super::permissions::admit(&identity, body)
    }
}

pub mod persistence {
    pub use super::super::persistence::DatabaseWaits;
}

pub mod readiness {
    pub use super::super::readiness::{ControlError, DaemonControl, PendingControlReplies};
}

pub mod remote_policy {
    pub use super::super::remote_policy::{catalog, key, CarriedConfinement, RemoteSource};
}

pub mod run_scope {
    pub use super::super::run_scope::{RunScope, RunScopes};
}

pub mod scope_describe {
    pub use super::super::scope_describe::{
        accept_confirmed_end, stamp_key, start, start_for_speech,
    };
}

pub mod scope_watch {
    pub use super::super::scope_watch::{Coverage, Key};
    #[cfg(unix)]
    pub use aft_base::scope_watch_events::revision;
    pub use aft_base::scope_watch_events::Source;
}

pub mod speech_startup {
    pub use super::super::speech_startup::Readiness;
}

pub mod stop_session {
    pub use super::super::stop_session::{key_for_principal, key_for_route};
}

pub mod tool_provider {
    pub use super::super::tool_provider::{
        check_program_scope, ledger_scope, CallerRole, LedgerEdge, RouteRole,
    };
}

pub mod wire {
    pub use super::super::wire::{
        build_tool_response_frame, ToolResponsePolicy, WriterFrame, WriterSender,
    };
}

pub mod bash {
    #[cfg(unix)]
    pub use super::super::bash::program_approval::ProgramReplyWindowForTest;
    pub use super::super::bash::program_approval::{DenialHandoffGate, TEST_DENIAL_HANDOFF};
    pub use super::super::bash::{
        answer_held_bash_calls_from_module_loop, handle_bash_deferred_completion,
        permission_grants_for_retry, submit_deferred_bash, BashDeferredCompletion, BashWaitCancel,
    };
}

pub mod standalone {
    pub use super::super::standalone::{
        approval_deadline, before_rerun_for_test, APPROVAL_WAIT_FOR_TEST, RERUN_BUDGETS_FOR_TEST,
    };

    pub fn reply(writer: &super::super::WriterSender, frame: &subc_protocol::Frame) -> bool {
        super::super::bash_elicitation::reverse::reply(writer, frame)
    }
}

#[cfg(feature = "test-hooks")]
pub use super::tool_dispatch::with_tool_access_budget_for_test;
pub use super::tool_dispatch::PLAIN_RUN_IO_BUDGET_FOR_TEST;

#[cfg(unix)]
pub fn register_lower_hooks() {
    super::lower_hooks::register();
}

#[cfg(unix)]
pub use super::rich_ui::display::{test_record_pin, with_test_resolver, RoutedTestSink};

#[cfg(unix)]
pub fn current_edit_view_schema_pin() -> String {
    super::tool_views::legacy_pins()
        .find(|pin| pin.starts_with("tp1:edit:"))
        .unwrap()
        .clone()
}

#[cfg(unix)]
pub fn current_bash_schema_pin() -> String {
    super::tool_provider::versions::current_pin_tools()
        .find(|tool| tool.name == "bash")
        .unwrap()
        .schema_pin()
        .encode()
        .unwrap()
}

// Health and status.
pub mod health_status {
    pub use super::super::diagnostics_findings::with_root_scan_clock_for_test;
    pub use super::super::health::{
        abbreviate_health_root, abbreviated_health_path, assemble_health_report,
        bash_task_retention_metrics, bash_watch_warning_wait_ms, budget_health_metrics,
        budget_health_metrics_with_limits, budget_health_report, build_health_diagnostic_rollup,
        build_health_diagnostic_rollup_from_actors, build_health_report, cache_unavailable_codes,
        compact_health_root, compact_write_ledger_root_ids, dispatch_liveness_metrics,
        duration_millis_u64, encoded_health_metrics_len, fresh_memory_census, health_lsp_metrics,
        insert_lifecycle_metrics, memory_census_deadline, memory_rollup_metrics,
        ordinary_ready_health_root, pending_bind_breadcrumb, progressing_health_root,
        reduce_health_root_details, refresh_metrics_bytes, render_cold_build_limiter_census,
        route_bind_deadline_refusal, take_bg_observability_logs_for_test,
        take_interactive_occupancy_logs_for_test, wait_for_next_rollup,
        warn_slow_running_interactive_jobs_after, with_data_store_failures, BgEventKind,
        BindAckLatencies, DataStoreFailedRoots, DeferredBashWaitGuard, DeletedTaskRetention,
        DispatchPathMetrics, HealthDiagnosticRollup, HealthRollupCache, HealthRollupWorker,
        ReapBlockerCensus, RollupWake, UnboundRetention, ALLOCATOR_SLACK_KIND,
        BG_OBSERVABILITY_INTERVAL, BIND_ACK_WINDOW, EXECUTOR_SCHEDULER_CONTENTION_DETAIL,
        HEALTH_BUILD_STALL_MS, HEALTH_DATA_STORE_FAILED_DETAIL_BYTES,
        HEALTH_DATA_STORE_FAILED_NAMED, HEALTH_METRICS_BUDGET_BYTES, HEALTH_PROJECT_BUDGET_BYTES,
        HEALTH_PROJECT_FIELDS, HEALTH_REPLY_HARD_LIMIT_BYTES, HEALTH_ROOT_DETAIL_CAP,
        HEALTH_SIZE_WORK, MEMORY_CENSUS_REPLY_MARGIN,
    };
    pub use super::super::health::{
        contention::{root_health_rollup_state, SNAPSHOT_CONTENTION_DEGRADED_AFTER},
        demand::{advance_memory_ages, next_background_delay, BACKGROUND_INTERVAL},
        dependencies::{Condition, Dependencies},
        index_planes::{
            data_store_failure_reason, IndexPlaneCounts, IndexPlaneOutageTracker, StatusCounts,
            INDEX_PLANE_OUTAGE_MS,
        },
        indexing_progress::indexing_detail,
        root_evidence::health_failure_evidence,
        storage_disk::{locate, State, Tracker},
        FINDINGS_SNAPSHOT_MAX_AGE_MS, HEALTH_ROLLUP_TTL,
    };
    pub use super::super::installed_routes::{clear_installed_routes, remove_route_channel};
    pub use super::super::readiness::AGENT_COMMANDS_OP;
    pub use super::super::request_decode::{decode_legacy_route_request, RouteRequest};
    pub use super::super::rich_ui::display::health as display_health;
    pub use super::super::route_bind::PendingBind;
    pub use super::super::route_delivery::install_route;
    pub use super::super::settings::PROJECT_SETTINGS_CAPABILITY;
    pub use super::super::watch_delivery::health_from_census;

    pub mod push {
        pub use super::super::super::detached_replay::{PushBuffer, SessionIdentities};
        pub use super::super::super::push::{
            drain_lossy_push_batch, drain_lossy_push_batch_with_hook, enqueue_lossy_push_frame,
            enqueue_lossy_push_frame_with_hook, fan_out_lossy_push_frame,
            fan_out_reliable_push_frame, process_lossy_push_envelope_batch,
            process_reliable_push_frame, CompletedTaskIds, LossyOverflow, StatusPushes,
        };
        pub use super::super::super::route_test_fixtures::{
            completion_frame_with_session, progress_routes, status_frame,
        };
        #[cfg(unix)]
        pub use super::super::super::wire::try_enqueue_writer_frame;
    }
    pub use super::super::route_test_fixtures::{route_identity, route_identity_with_harness};

    pub mod perf_sweep {
        #[cfg(target_os = "linux")]
        pub use super::super::super::perf_sweep::parse_proc_snapshot;
        pub use super::super::super::perf_sweep::{
            acquire, arguments, collect, iso_seconds, parse_log, summarize_profile, Args,
            LOG_BYTES, LOG_LINES, PROFILE_BYTES,
        };
        #[cfg(unix)]
        pub use super::super::super::perf_sweep::{child_output, profile_result, STDERR_BYTES};
    }
}
