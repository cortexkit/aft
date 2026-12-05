//! Internal access for the views integration target.

pub use crate::subc::deferred_reply::deliver_resolved_subc_response;
pub use crate::subc::deferred_responses::ResolvedSubcResponse;
pub use crate::subc::management_dispatch::submit_provider_read;
pub use crate::subc::request_decode::{decode_legacy_route_request, RouteRequest};
pub use crate::subc::result_recovery::project_held_ledger_result;
pub use crate::subc::tool_dispatch::{
    admit_confined_call_name, handle_tool_call_with_capabilities, PlainToolRun,
};

pub mod fixtures {
    pub use crate::subc::consent_fixtures::test_root;
    pub use crate::subc::provider_fixtures::{test_ctx, test_request_meta};
    pub use crate::subc::route_test_fixtures::{route_identity, route_identity_with_harness};
}

pub mod subc {
    pub mod access_grants {
        pub use crate::subc::access_grants::{
            alfonso_worker, policy_scope_key, register, scope_key,
        };
    }

    pub mod active_calls {
        pub use crate::subc::active_calls::RequestFrameMeta;
    }

    pub mod call_policy {
        pub use crate::subc::call_policy::with_tool_call_policy;
    }

    pub mod carrier_read_only {
        pub use crate::subc::carrier_read_only::ALLOWED_TOOLS;
    }

    pub mod consent {
        pub use crate::subc::consent::held_frame;
    }

    pub mod drain {
        pub use crate::subc::drain::ModuleDrainWindow;
    }

    pub mod health {
        pub use crate::subc::health::DispatchPathMetrics;
    }

    pub mod installed_routes {
        pub use crate::subc::installed_routes::RouteIdentity;
    }

    pub mod manifest {
        pub use crate::subc::manifest::build_manifest;

        pub fn build_manifest_without(
            disabled: &[String],
        ) -> subc_protocol::manifest::ModuleManifest {
            crate::subc::manifest::build_manifest_without(disabled)
        }
    }

    pub mod persistence {
        pub use crate::subc::persistence::DatabaseWaits;
    }

    pub mod remote_policy {
        pub use crate::subc::remote_policy::{
            catalog, confined, confinement_from_memory, session_preset_key,
        };
    }

    pub mod rich_ui {
        pub mod admission {
            pub use crate::subc::rich_ui::admission::{
                prepare, prepare_with_manifest, reject_non_carrier, Operation,
            };
        }

        pub mod authorization {
            pub use crate::subc::rich_ui::authorization::set_test_manifest_for_test;
        }

        pub mod bash_output {
            pub use crate::subc::rich_ui::bash_output::{
                envelope, page, Cursor, Offsets, ITEM_BYTES, PAGE_BYTES, ROW_WORK,
            };
        }

        pub mod bash_watch {
            pub use crate::subc::rich_ui::bash_watch::Watch;
        }

        pub mod carrier {
            pub use crate::subc::rich_ui::carrier::{
                error_body, response_body, result_schema, validate_body, ANSWER_BYTES,
            };
        }

        pub mod display {
            pub use crate::subc::rich_ui::display::{
                announce_retained, bash_reply, bash_reply_in, bash_reply_persisted,
                bash_reply_persisted_in, bash_terminal, check_reader, current_task, display_limits,
                emit_batch, enabled, enqueue_batch, enter, file, file_bodies, handler_ready, key,
                next_display_entry, person_answered, read, read_for_reader, register, register_in,
                relative, reply, reply_in, retry_reply, start, Capture, Captures, Guard,
                Publication, Writer, ADMISSION_WAIT, CALLS,
            };
            pub use crate::subc::rich_ui::display::{
                wait_for_empty_outbox_scan_for_test, with_outbox, ACTIVE, TEST_SINK,
            };

            pub mod bash_tail {
                pub use crate::subc::rich_ui::display::bash_tail::from_streams;
            }

            pub fn render_bash_tail(
                metadata: &aft_engine::bash_background::persistence::PersistedTask,
                stdout: &str,
                stderr: &str,
                remask: &dyn Fn(&str) -> Option<String>,
            ) -> Option<serde_json::Value> {
                crate::subc::rich_ui::display::bash_tail(metadata, stdout, stderr, remask)
            }

            pub mod counters {
                pub use crate::subc::rich_ui::display::counters::{
                    count, snapshot, value_for_test, Counter,
                };
            }

            pub mod edit_hunks {
                pub use crate::subc::rich_ui::display::edit_hunks::{
                    bytes, capture_no_match, diff, Hunks, NO_MATCH_CAPTURES,
                };
            }

            pub mod notice_pull {
                pub use crate::subc::rich_ui::display::notice_pull::{
                    prepare_for_display, publish_awaited_with, stage, stage_after_views,
                    stage_for_display, stage_pending, stage_with_contention,
                };
            }
        }

        pub mod jcs_number {
            pub use crate::subc::rich_ui::jcs_number::canonical_number_text;
        }

        pub mod notices {
            pub use crate::subc::rich_ui::notices::{
                body, bounded_tail, fit_preview, for_awaited_work, for_send, pull, PullRecord,
                WRITER_CAPABILITY,
            };

            pub mod views {
                pub use crate::subc::rich_ui::notices::views::{view, view_pins};
            }
        }

        pub mod operations {
            pub use crate::subc::rich_ui::operations::{fixed_message, operations};
        }

        pub mod outbox {
            pub use crate::subc::rich_ui::outbox::{
                ceilings, Outbox, PreparedBatch, EXPIRY, MAX_BYTES, MAX_CALLS,
            };
            pub use aft_engine::bash_background::frames::Identity;

            pub mod reads {
                pub use crate::subc::rich_ui::outbox::reads::{ReadCache, MIN_READ_WINDOW};
            }
        }

        pub mod records {
            pub use crate::subc::rich_ui::records::{
                bash_schema, cut_detail, files_schema, object, size,
            };
        }

        pub mod schema {
            pub use crate::subc::rich_ui::schema::{
                check_schema, validate, Construct, SchemaError,
            };
        }

        pub mod session {
            pub use crate::subc::rich_ui::session::{
                principal, resolve, ProofCapabilities, Session,
            };
        }

        pub mod session_reads {
            pub use crate::subc::rich_ui::session_reads::{file_kind, SCANNED_BYTES};
        }
    }

    pub mod root_maintenance {
        pub use crate::subc::root_maintenance::RootMeta;
    }

    pub mod root_presence {
        pub use crate::subc::root_presence::RootPresence;
    }

    pub mod root_reaping {
        pub use crate::subc::root_reaping::reap_idle_roots_with_presence;
    }

    pub mod route_state {
        pub use crate::subc::route_state::{RouteChannel, RouteIdentityData};
    }

    pub mod route_trust {
        pub use crate::subc::route_trust::{principal_id, BindTrust};
    }

    pub mod task_scope_runtime {
        pub use crate::subc::task_scope_runtime::display_startup_observer::{
            install_startup_observer, Step,
        };
        pub use crate::subc::task_scope_runtime::run_subc_mode_with_probe;
    }

    pub mod tool_provider {
        pub use crate::subc::tool_provider::{
            admit, catalog, describe, head_catalog_key, ledger_scope, recognized_operation,
            route_head_call_name, runner_tool_name, served_tools, tools, tools_for_session,
            CallerRole, CatalogPreset, LedgerEdge, RouteRole, METADATA,
        };

        pub mod versions {
            pub use crate::subc::tool_provider::versions::current_pin_tools;
        }
    }

    pub mod tool_views {
        pub use crate::subc::tool_views::{
            answer, bus_snapshot, has_bash_tail, notice_view_pins, versioned_source_for, view,
            Shipped, BASH_LOCAL_REQUIRED_DESCRIPTION_PIN, BASH_REMOTE_REQUIRED_DESCRIPTION_PIN,
            BASH_SEMANTICS, SHIPPED, VERSIONED_VIEW_PINS,
        };

        pub mod current {
            pub use crate::subc::tool_views::current::{CATALOG_DIGEST, PREVIOUS_CATALOG_DIGEST};
        }
    }

    pub mod wire {
        pub use crate::subc::wire::{build_carrier_response_frame, ToolResponsePolicy};
    }
}
