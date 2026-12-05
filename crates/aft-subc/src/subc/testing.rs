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
        pub use super::super::super::provider_fixtures::{
            bind_config_without_indexes, route_identity, route_identity_with_trust,
            test_request_meta,
        };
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
