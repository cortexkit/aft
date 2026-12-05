//! Re-exports for external test harnesses. The implementation modules
//! remain private to the crate.

pub use super::active_calls::{
    active_tool_call_is_registered, cancel_all_active_tool_calls, ActiveToolCall, ActiveToolCalls,
    PersistentCancelSignal, RequestFrameMeta,
};
pub use super::bash_elicitation::BASH_ELICITATION_CREATE_METHOD;
pub use super::consent_fixtures::{shell_fixture_arguments, test_root};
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
pub use super::task_scope_runtime::run_module_loop;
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
        refused_answer, request_params, run_with_consent, scope_before_db, scope_reason,
        scope_reason_path, selector, set_hold_budget_for_test, transport, with_db, with_db_handle,
        withdraw_macos_permission_cards, Applied, ConsentCall, ConsentError, ConsentEvent,
        ConsentFuture, ConsentReceipt, ConsentRouteKey, ConsentTransport, HeldCall, Hold,
        ParkedAsk, Prep, Prepared, RouteHold, RunPermissionBudget, Settlement, SettlementOwner,
        SubcConsentTransport, ACCESS_RETRY_MESSAGE, ACCESS_TIMEOUT, CONSENT_TEST_LOCK, HELD,
        LIVE_COVERABLE, READ_FILE_SCOPE_REASON, REATTACHED, RERUN_MARGIN, UNARY_TIMEOUT,
        WRITE_TREE_SCOPE_REASON,
    };

    pub mod expiry {
        pub use super::super::super::consent::expiry::{start, touch, Sweep, IDLE_MS};
    }

    pub mod sandbox_escape {
        pub use super::super::super::consent::sandbox_escape::{
            complete, decode_elicitation_id, decode_record, preflight_response, refused_answer,
            request_params, AnswerRecord, CardFields, CardRequest,
        };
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
        register, restore_launch, restore_launch_before, scope_grants_denial, scope_key, validate,
    };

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
    pub use super::super::permissions::{home_folders, list, stop_folder_tasks_in};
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
        check_program_scope, ledger_scope, LedgerEdge, RouteRole,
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
        submit_deferred_bash, BashWaitCancel,
    };
}

pub mod standalone {
    pub use super::super::standalone::{
        approval_deadline, before_rerun_for_test, reply, APPROVAL_WAIT_FOR_TEST,
        RERUN_BUDGETS_FOR_TEST,
    };
}

pub use super::tool_dispatch::PLAIN_RUN_IO_BUDGET_FOR_TEST;

// Health and status.
pub mod health_status {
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
        take_interactive_occupancy_logs_for_test, warn_slow_running_interactive_jobs_after,
        with_data_store_failures, BgEventKind, BindAckLatencies, DataStoreFailedRoots,
        DeferredBashWaitGuard, DeletedTaskRetention, DispatchPathMetrics, HealthDiagnosticRollup,
        HealthRollupCache, HealthRollupWorker, ReapBlockerCensus, RollupWake, UnboundRetention,
        ALLOCATOR_SLACK_KIND, BG_OBSERVABILITY_INTERVAL, BIND_ACK_WINDOW,
        EXECUTOR_SCHEDULER_CONTENTION_DETAIL, HEALTH_BUILD_STALL_MS,
        HEALTH_DATA_STORE_FAILED_DETAIL_BYTES, HEALTH_DATA_STORE_FAILED_NAMED,
        HEALTH_METRICS_BUDGET_BYTES, HEALTH_PROJECT_BUDGET_BYTES, HEALTH_PROJECT_FIELDS,
        HEALTH_REPLY_HARD_LIMIT_BYTES, HEALTH_ROOT_DETAIL_CAP, HEALTH_SIZE_WORK,
        MEMORY_CENSUS_REPLY_MARGIN,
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
        pub use super::super::super::perf_sweep::{
            acquire, arguments, collect, iso_seconds, parse_log, summarize_profile, Args,
            LOG_BYTES, LOG_LINES, PROFILE_BYTES,
        };
        #[cfg(unix)]
        pub use super::super::super::perf_sweep::{child_output, profile_result, STDERR_BYTES};
    }
}

// Shells and bash integration harness.
pub mod shells_bash {
    use super::super as implementation;

    impl implementation::health::DispatchPathMetrics {
        pub fn snapshot_without_pending_binds_for_test(&self) -> serde_json::Value {
            self.snapshot(&std::collections::HashMap::new())
        }

        #[cfg(unix)]
        pub fn register_completion_registry_for_test(
            &self,
            root: aft_engine::path_identity::ProjectRootId,
            registry: aft_engine::bash_background::BgTaskRegistry,
        ) {
            self.completion_delivery
                .registries
                .lock()
                .unwrap()
                .insert(root, registry);
        }
    }

    #[cfg(unix)]
    pub fn shipped_bash_pin_for_test() -> String {
        implementation::tool_views::SHIPPED
            .keys()
            .find(|pin| pin.starts_with("tp1:bash:"))
            .unwrap()
            .clone()
    }

    pub use implementation::active_calls::RouteDetachPolicy;
    pub use implementation::bash_elicitation::{
        bash_elicitation_request_body, handle_bash_elicitation_reply, PendingBashAsk,
        ReverseCorrKey,
    };
    pub use implementation::bash_route_fixture::call_v1_bash;
    pub use implementation::detached_replay::{PushBuffer, SessionIdentities};
    pub use implementation::management::ManagementIdentity;
    pub use implementation::management_dispatch::{management_response_body, send_provider_error};
    pub use implementation::root_maintenance::RootMeta;
    pub use implementation::route_test_fixtures::{
        completion_task, push_frame_task_id, route_identity, route_identity_with_harness,
        route_identity_with_trust,
    };
    pub use implementation::writer::write_frame_contiguous;
    pub mod bash_wait_fixture {
        pub use super::implementation::bash::wait_fixture::{
            assert_deferred_wait_entrypoint, running_bash_stub,
        };
    }

    pub mod bash {
        pub use super::super::bash::*;
        pub use super::implementation::bash::handoff::build_detached_frame;
        #[cfg(unix)]
        pub use super::implementation::bash::stateful_module_drain_reply_for_test;
        pub use super::implementation::bash::timing_hooks::*;
        pub use super::implementation::bash::{
            accepted_runon_launch_reply, answer_yielded_bash_call, await_runon_launch_reply,
            bash_result_from_response, blocking_cap_handoff_response, cached_runon_launch_reply,
            copy_response, detach_held_bash_in_background, detach_held_bash_sync,
            foreground_runon_reply, held_bash_handoff_action, log_runon_refusal,
            observe_completed_bash_result, observe_deferred_bash_wait,
            prepare_bash_elicitation_plan, provider_shell_selector, recheck_runon_capture,
            refuse_run_permission_ask, run_deferred_bash_wait, runner_head_route,
            send_ready_bash_result, settled_runon_launch_reply, startup_deadline_response,
            submit_deferred_bash, wait_for_bash_reply_deadline, BashDeferredCompletion,
            RouteBashCancel, REMOTE_ADMISSION_PENDING_NOTE,
        };
    }

    pub mod call_yield {
        pub use super::implementation::call_yield::NotYieldable;
    }

    pub mod drain {
        pub use super::super::drain::*;
        pub use super::implementation::drain::{
            BashDetachTarget, BashHoldPhase, BashLoopAnswer, HeldBashCalls, ProgressLifetimeGuard,
        };
    }

    pub mod push {
        #[cfg(unix)]
        pub use super::implementation::push::{
            fan_out_reliable_push_frame, process_reliable_push_frame, CompletedTaskIds,
        };
        #[cfg(unix)]
        pub use super::implementation::push_subscriptions::RetryBuffer;
        #[cfg(unix)]
        pub use super::implementation::runner_notices::test_endpoint::capture;
    }

    pub mod stop_session {
        pub use super::super::stop_session::*;
        #[cfg(unix)]
        pub use super::implementation::stop_session::stop_shells;
        pub use super::implementation::stop_session::{stop_shells_before_saved, StopWitnesses};
    }

    pub mod step_order {
        pub use super::implementation::step_order::Admission;
    }

    pub mod scope_background_tasks {
        pub use super::implementation::scope_background_tasks::*;
    }

    pub mod shells {
        pub use super::implementation::shells::{admission, capture, output, runtime, state, wire};
    }
}

// Tool provider and catalog harness.
pub mod provider {
    pub use super::super::active_calls::{
        apply_route_work_disposition, claim_active_tool_call, finish_active_tool_call,
        submit_active_tool_call, RouteDetachPolicy, RouteWorkDisposition,
    };
    pub use super::super::deferred_responses::PendingSubcResponses;
    pub use super::super::management_dispatch::submit_provider_read;
    #[cfg(target_os = "linux")]
    pub use super::super::task_scope_runtime::with_module_runtime_stack;

    pub fn sandbox_trust(trust: super::BindTrust) -> aft_engine::sandbox_spawn::PrincipalTrust {
        trust.sandbox_trust()
    }

    pub mod fixtures {
        pub use super::super::super::consent_fixtures::test_root;
        pub use super::super::super::provider_fixtures::{bind_config_without_indexes, test_request_meta};
        pub use super::super::super::route_test_fixtures::{route_identity, route_identity_with_trust};
    }

    pub mod manifest {
        pub use super::super::super::manifest::provider_test::*;
    }

    pub mod installed_routes {
        pub use super::super::super::installed_routes::remove_route_channel;
        pub use super::super::installed_routes::insert_route_channel;
    }

    pub mod remote_policy {
        pub use super::super::super::remote_policy::{
            confined, lookup, policy_unavailable, source,
        };
        pub use super::super::remote_policy::{catalog, key};
    }

    pub mod tool_provider {
        pub use super::super::super::tool_provider::{
            admit, admit_as, admit_on_route_at, build_tools, catalog, catalog_content_digest,
            catalog_for_route, catalog_for_session_with, describe, hashline_edit_description,
            hashline_tag_source_sentence, ledger_scope, legacy_file_path_digests,
            log_scoped_preset_refusal_at, model_uses_patch, prepare_admission,
            recognized_operation, resolve_caller_role, resolve_tool_references,
            route_head_call_name, route_role, runner_tool_name, same_tool, served_tools,
            tool_references, tools, tools_for_session, unserved_argument, validate_catalog_request,
            validate_catalog_request_with_default, CallerRole, CatalogPreset, HeadSettings,
            LedgerEdge, RenderedCatalog, RouteRole, ServedTool, ADMISSION_WORK,
            BARE_TOOL_REFERENCE_FORMS, METADATA, READER_TOOLS, RUNNER_HEAD_TOOLS,
            SCOPED_PRESET_REFUSALS, SCOPED_PRESET_REFUSAL_STATE_LIMIT,
            SCOPED_PRESET_REFUSAL_TEST_LOCK, SCOPED_PRESET_REFUSAL_WINDOW, UNSCOPED_DEFAULT_PRESET,
            VALIDATORS_COMPILED, VALIDATOR_BUILD_GATE,
        };
        pub use aft_engine::blocking_wait::WORKER_REPLY_MARGIN_MS;

        pub mod guidance {
            pub use super::super::super::super::tool_provider::guidance::{
                checked_set, render, render_facts, MACOS_PS_NOTE,
            };
        }

        pub mod versions {
            pub use super::super::super::super::tool_provider::versions::routed::record_pin;
            pub use super::super::super::super::tool_provider::versions::{
                current_pin_tools, digest, legacy_admission_major, legacy_catalog, shipped_major,
                version, PUBLISH_TOOL_VERSIONS, SHIPPED, VERSIONS,
            };
            pub mod routed {
                pub use super::super::super::super::super::tool_provider::versions::routed::wire_refusal;
            }
        }

        pub mod remote_pins {
            pub use super::super::super::super::tool_provider::remote_pins::{
                hashline_edit_pin, parse, validate,
            };
        }
    }

    pub mod tool_views {
        pub mod current {
            pub use super::super::super::super::tool_views::current::{
                CATALOG_DIGEST, PREVIOUS_CATALOG_DIGEST,
            };
        }
        pub use super::super::super::tool_views::{
            answer, bus_snapshot, has_bash_tail, notice_view_pins, versioned_source_for, view,
            Shipped, BASH_LOCAL_REQUIRED_DESCRIPTION_PIN, BASH_REMOTE_REQUIRED_DESCRIPTION_PIN,
            BASH_SEMANTICS, SHIPPED, VERSIONED_VIEW_PINS,
        };
    }

    pub mod remote_calls {
        pub use super::super::super::remote_calls::{
            admission_refusal, admit_scope, locally_bound_root, registered_root, TEST_REGISTRY,
        };
        pub mod authorization {
            pub use super::super::super::super::remote_calls::authorization::denied;
        }
        pub mod dispatch {
            pub use super::super::super::super::remote_calls::dispatch::operation;
        }
        pub mod record {
            pub use super::super::super::super::remote_calls::record::Db;
        }
        pub mod fixtures {
            pub use super::super::super::super::remote_calls::fixtures::{registry, stamp};
        }
        pub mod remote_bash {
            #[cfg(target_os = "linux")]
            pub use super::super::super::super::remote_calls::remote_bash::TEST_LAUNCHER;
            pub use super::super::super::super::remote_calls::remote_bash::{
                check_remote_arguments, non_linux_refusal, unavailable, BACKGROUND,
            };
        }
    }

    pub mod codemode {
        pub use super::super::super::codemode::{
            head_access_differences, is_scope_owner_route, overlay, principal_access_class,
            worker_authority_route, SavedPolicies, RUN_OWNER_NOT_BOUND,
        };
    }

    pub mod flow_read {
        pub use super::super::super::flow_read::principal_is_flow_read_carrier;
    }

    pub mod gh_shim_session {
        pub use super::super::super::gh_shim_session::route_scopes_with_speech;
    }

    pub mod codemode_owners {
        pub use super::super::super::codemode_owners::{admit_frame, save, FrameAdmission};
    }

    pub mod rich_ui {
        pub mod notices {
            pub use super::super::super::super::rich_ui::notices::view;
        }
        pub mod records {
            pub use super::super::super::super::rich_ui::records::{bash_schema, files_schema};
        }
    }

    pub mod scope_describe {
        pub use super::super::super::scope_describe::{describe_timeout, finish_confirmed_end};
        pub use super::super::super::testing::scope_describe::*;
        pub mod remote {
            pub use super::super::super::super::scope_describe::remote::TEST_POLL_INTERVAL;
        }
    }

    pub mod scope_workdir_tests {
        pub use super::super::super::workdir_test_observer::{
            observe_next_comparison, take_comparison_observer,
        };
    }

    pub mod consent {
        pub use super::super::super::consent::TestTransportGuard;
        pub use super::super::consent::*;
    }

    pub mod runner_notices {
        pub use super::super::super::runner_notices::nudge_request;
        pub mod notice_templates {
            pub use super::super::super::super::runner_notices::notice_templates::{
                code_search_slots, templates, Notice, Target, CODE_SEARCH, DRIFTING, IDENTICAL,
                PREFER_TOOL,
            };
        }
    }

    pub mod queued_call {
        pub use super::super::super::queued_call::{release_route, Deadline};
    }

    pub mod scope_background_tasks {
        pub use super::super::super::scope_background_tasks::OPERATION;
    }
    pub mod diagnostics_findings {
        pub use super::super::super::diagnostics_findings::OPERATION;
    }
    pub mod permissions {
        pub use super::super::super::permissions::{LIST_OPERATION, REVOKE_OPERATION};
    }
}
