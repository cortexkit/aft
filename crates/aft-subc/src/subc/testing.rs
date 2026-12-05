//! Re-exports for the external consent harness. The implementation modules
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
    pub use implementation::shell_route_fixtures::{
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
