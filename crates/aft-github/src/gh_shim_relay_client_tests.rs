use std::collections::VecDeque;
use std::ffi::OsString;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{json, Value};
use subc_protocol::{Flags, Frame, FrameType, ModuleHelloAckBody, Priority, PROTOCOL_VERSION};
use subc_transport::connection_file::{self, ConnectionInfo, Endpoint, SCHEMA_VERSION};

use super::super::{
    classify, dispatch_r3_with_relay_at, AgentBinding, Classification, Manifest, RefusalCode,
    RungDetermination, RungRecordProvenance, StatePaths, OUTCOME_UNKNOWN_EXIT_STATUS,
    REFUSAL_EXIT_STATUS,
};
use super::*;

#[test]
fn catalog_state_gates_gh_routing_and_relay_holders() {
    let entry = |module_id, operation, state| {
        let mut data = json!({
            "module_id": module_id,
            "roles": [{"role":"management_surface", "operations":[{"name":operation,"kind":"query"}],
                       "config_schema":{},"observability":[],"identity_scope":[]}],
            "control_ops": []
        });
        if let Some(state) = state {
            data["state"] = json!(state);
        }
        serde_json::from_value::<subc_client_rs::CatalogEntry>(data).unwrap()
    };
    use super::super::{route_holder, ROUTING_HOLDER_MODULE_ID, ROUTING_OPERATION};

    for (state, expected) in [
        (Some("stopped"), false),
        (Some("running"), true),
        (Some("restarting"), true),
        (Some("starting"), true),
        (None, true),
    ] {
        let router = entry(ROUTING_HOLDER_MODULE_ID, ROUTING_OPERATION, state);
        let stopped_other = entry("other", ROUTING_OPERATION, Some("stopped"));
        let holder = route_holder(&[router, stopped_other]);
        assert_eq!(
            holder.module_id.as_deref(),
            expected.then_some(ROUTING_HOLDER_MODULE_ID)
        );
        assert!(holder.unexpected_advertisers.is_empty());

        let relay = entry(RELAY_MODULE_ID, BOT_REQUEST_OPERATION, state);
        assert_eq!(
            relay_holder(&[relay]).as_deref(),
            expected.then_some(RELAY_MODULE_ID)
        );
    }
}

fn assert_approved_background_refusal(
    refusal: crate::gh_shim_speech::Refusal,
    code: &str,
    message: &str,
) {
    let wire = refusal.wire_data();
    match daemon_refusal(
        wire["refusal_code"].as_str().unwrap(),
        wire["stage"].as_str().unwrap(),
        wire["message"].as_str().unwrap(),
        &RefusalFacts::default(),
    ) {
        RouteOutcome::RelayRefusal { code: actual, text } => {
            assert_eq!(actual, code);
            assert_eq!(text, format!("{code}: {message}"));
        }
        _ => panic!("expected a typed background bot-write refusal"),
    }
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "gh_shim::relay_client::tests::approved_background_render_probe",
            "--nocapture",
        ])
        .env(
            "AFT_TEST_RENDERED_REFUSAL",
            serde_json::to_string(&wire).unwrap(),
        )
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(86));
    assert_eq!(
        String::from_utf8(output.stderr).unwrap(),
        format!("gh-shim: gh_shim_seam_refusal: {code}: {message}\n")
    );
}

#[test]
fn approved_background_render_probe() {
    let Ok(wire) = std::env::var("AFT_TEST_RENDERED_REFUSAL") else {
        return;
    };
    let wire: Value = serde_json::from_str(&wire).unwrap();
    let outcome = daemon_refusal(
        wire["refusal_code"].as_str().unwrap(),
        wire["stage"].as_str().unwrap(),
        wire["message"].as_str().unwrap(),
        &RefusalFacts::default(),
    );
    let root = tempfile::tempdir().unwrap();
    let paths = StatePaths::from_root(root.path().to_path_buf());
    let binding = AgentBinding {
        repo: "owner/repo".into(),
        agent_id: "agent-a".into(),
    };
    std::process::exit(super::super::governed_outcome_status(
        &paths, &binding, 0, outcome,
    ));
}

#[test]
fn approved_background_identity_text_is_preserved() {
    assert_approved_background_refusal(
        crate::gh_shim_speech::Refusal::new(crate::gh_shim_speech::Code::IdentityConflict, "binding_changed"),
        "task_gh_identity_conflict",
        "this command's bot identity no longer matches the repository's bot (binding_changed); start the command again from a live session.",
    );
}

#[test]
fn approved_background_policy_text_is_preserved() {
    assert_approved_background_refusal(
        crate::gh_shim_speech::Refusal::new(crate::gh_shim_speech::Code::PolicyDenied, "manifest_rollback"),
        "task_gh_policy_denied",
        "this GitHub write is not allowed for bots, or wasn't when the shell started (manifest_rollback). Nothing was sent. Start the command again in a new shell.",
    );
}

#[test]
fn approved_background_temporary_text_is_preserved() {
    assert_approved_background_refusal(
        crate::gh_shim_speech::Refusal::new(crate::gh_shim_speech::Code::AuthorityUnavailable, "serving_lock_unavailable"),
        "task_gh_authority_unavailable",
        "bot writes from background commands are briefly unavailable (serving_lock_unavailable); retry in a few seconds.",
    );
}

#[test]
fn approved_background_lasting_text_is_preserved() {
    assert_approved_background_refusal(
        crate::gh_shim_speech::Refusal::new(crate::gh_shim_speech::Code::AuthorityUnavailable, "snapshot_invalid"),
        "task_gh_authority_unavailable",
        "this command's bot-write permission cannot be verified (snapshot_invalid); start the command again from a live session, and tell the operator if it repeats.",
    );
}

#[test]
fn approved_background_ended_text_is_preserved() {
    assert_approved_background_refusal(
        crate::gh_shim_speech::Refusal::scoped(crate::gh_shim_speech::Code::ScopeEnded, "ended_previously", crate::gh_shim_speech::ScopeRole::Run),
        "task_gh_scope_ended",
        "the codemode program this command started from has ended (ended_previously), so it can no longer write as the bot; start the command again from a live session.",
    );
}

#[test]
fn approved_background_unknown_text_is_preserved() {
    assert_approved_background_refusal(
        crate::gh_shim_speech::Refusal::scoped(crate::gh_shim_speech::Code::ScopeUnknown, "not_synced", crate::gh_shim_speech::ScopeRole::Head),
        "task_gh_scope_unknown",
        "AFT could not confirm that the head session this command started from is still active (not_synced); retry in a minute.",
    );
}

#[test]
fn poisoned_diagnostic_stage_remains_readable_and_updateable() {
    let stage = Mutex::new(ProbeStage::CatalogList);
    assert!(std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let _guard = stage.lock().unwrap();
        panic!("injected diagnostic holder panic");
    }))
    .is_err());
    assert!(matches!(*lock_probe_stage(&stage), ProbeStage::CatalogList));
    *lock_probe_stage(&stage) = ProbeStage::Request;
    assert!(matches!(*lock_probe_stage(&stage), ProbeStage::Request));
}

/// Plexus's closed refusal taxonomy, copied from plexus-core's
/// `tests/github_acceptance/main.rs` (see tests/fixtures/plexus/SOURCE.md).
const CLOSED_CODES: &[&str] = &[
    "assertion_absent",
    "assertion_malformed",
    "assertion_signature_invalid",
    "assertion_expired",
    "assertion_not_yet_valid",
    "assertion_wrong_surface",
    "assertion_key_unavailable",
    "assertion_scope_absent",
    "agent_handle_unknown",
    "agent_handle_mismatch",
    "assertion_binding_generation_stale",
    "agent_repository_conflict",
    "repository_unbound",
    "request_kind_unmapped",
    "request_field_forbidden",
    "nonce_payload_mismatch",
    "nonce_in_flight",
    "handle_disabled",
    "probe_unproven",
    "module_grant_absent",
    "agent_grant_absent",
    "agent_grant_excludes_request",
    "assertion_scope_excludes_request",
    "policy_blocked",
    "approval_agent_mismatch",
    "approval_expired",
    "approval_denied",
    "comment_author_mismatch",
    "issue_author_mismatch",
    "stale_authority",
    "pipeline_denied",
    "handle_credential_unresolvable",
    "handle_credential_rejected",
    "vendor_rejected",
    "pre_dispatch_read_incomplete",
    "not_present",
    "issue_edit_not_own",
    "store_failure",
];

/// One row per class: the codes the shim treats that way. Every closed code
/// not listed here must classify as unknown (surfaced, never retried).
const CLASS_TABLE: &[(CodeClass, &[&str])] = &[
    (
        CodeClass::Transient,
        &[
            "nonce_in_flight",
            "assertion_key_unavailable",
            "store_failure",
            "pre_dispatch_read_incomplete",
            "handle_credential_unresolvable",
        ],
    ),
    (
        CodeClass::Remint,
        &[
            "assertion_expired",
            "assertion_not_yet_valid",
            "assertion_binding_generation_stale",
        ],
    ),
    (CodeClass::OutcomeUnknown, &["outcome_unknown"]),
    (
        CodeClass::Terminal,
        &[
            "agent_repository_conflict",
            "repository_unbound",
            "request_kind_unmapped",
            "request_field_forbidden",
            "comment_author_mismatch",
            "issue_author_mismatch",
            "issue_edit_not_own",
            "not_present",
            "vendor_rejected",
            "nonce_payload_mismatch",
            "policy_blocked",
            "agent_grant_absent",
            "agent_grant_excludes_request",
        ],
    ),
    (
        CodeClass::PlexusSetup,
        &[
            "module_grant_absent",
            "agent_handle_unknown",
            "agent_handle_mismatch",
            "handle_disabled",
            "probe_unproven",
            "assertion_scope_absent",
            "assertion_signature_invalid",
            "assertion_malformed",
            "assertion_wrong_surface",
        ],
    ),
];

#[test]
fn retry_classes_cover_plexus_closed_codes_one_row_per_class() {
    for (class, codes) in CLASS_TABLE {
        for code in *codes {
            assert_eq!(classify_code(code), *class, "{code}");
            // Codes can carry `{...}` detail; the prefix decides the class.
            assert_eq!(
                classify_code(&format!("{code}{{detail: x}}")),
                *class,
                "{code} with detail"
            );
        }
    }
    for code in CLOSED_CODES {
        let listed = CLASS_TABLE.iter().any(|(_, codes)| codes.contains(code));
        if !listed {
            assert_eq!(classify_code(code), CodeClass::Unknown, "{code}");
        }
    }
    for (_, codes) in CLASS_TABLE {
        for code in *codes {
            assert!(
                CLOSED_CODES.contains(code) || *code == "outcome_unknown",
                "{code} is not in plexus's closed taxonomy"
            );
        }
    }
    assert_eq!(classify_code("brand_new_code"), CodeClass::Unknown);
    assert_eq!(classify_code("module_warming"), CodeClass::Transient);
    assert_eq!(
        classify_code("handle_credential_unresolvable{class: transient}"),
        CodeClass::Transient
    );
    assert_eq!(
        classify_code("handle_credential_unresolvable{class: permanent}"),
        CodeClass::Unknown
    );
}

#[test]
fn agent_repository_conflict_names_both_agents() {
    let text = plexus_refusal_text(
        "agent_repository_conflict{claimed_agent: alfonso-aft, bound_agent: alfonso-plexus}",
        &RefusalFacts::default(),
    );
    assert!(text.contains("speaks as agent alfonso-aft"), "{text}");
    assert!(text.contains("bound to agent alfonso-plexus"), "{text}");
    assert_eq!(text, "Plexus refused the bot write: agent_repository_conflict{claimed_agent: alfonso-aft, bound_agent: alfonso-plexus}. This command speaks as agent alfonso-aft, but the repository is bound to agent alfonso-plexus. Nothing reached GitHub. An operator must fix the setup, grants, or policy.");
}

fn refusal_explanation(reply: Value) -> String {
    match parse_reply(&ok_envelope(reply)) {
        Reply::Refused { code, facts, .. } | Reply::ModuleRefused { code, facts } => {
            plexus_refusal_text(&code, &facts)
        }
        other => panic!("not a refusal: {other:?}"),
    }
}

#[test]
fn plexus_numeric_field_refusals_keep_the_field_and_do_not_retry() {
    for field in ["number", "comment_id"] {
        let expected = format!("request_field_forbidden{{field: {field}}}");
        for retry in [None, Some(false)] {
            let mut result = json!({"status": "refused", "refusal_code": expected});
            if let Some(retry) = retry {
                result["retry_same_nonce"] = json!(retry);
            }
            let reply = parse_reply(&ok_envelope(json!({"result": result})));
            let Reply::Refused { code, facts, .. } = reply else {
                panic!("expected a Plexus refusal, got {reply:?}");
            };
            assert_eq!(code, expected);
            assert_eq!(facts.retry_same_nonce, retry);
            assert_eq!(classify_code(&code), CodeClass::Terminal);
            assert_eq!(
                plexus_refusal_text(&code, &facts),
                format!("Plexus refused the bot write: {expected}. The request contains a forbidden field. Nothing reached GitHub. The agent must change the request.")
            );
        }
    }
}

#[test]
fn refusal_explanation_preserves_plexus_detail_message_verbatim() {
    let refusal = json!({"status":"refused","refusal_code":"pr_edit_not_own","code":"pr_edit_not_own","detail":{"message":"'pr edit' changes only pull requests this repository's bot opened (<bot>); #<n> was opened by <author>. Ask the author, or run it as the operator with GH_SHIM_BYPASS=operator."},"retry_same_nonce":false});
    assert_eq!(refusal_explanation(json!({"result": refusal.clone()})), "Plexus refused the bot write: pr_edit_not_own. 'pr edit' changes only pull requests this repository's bot opened (<bot>); #<n> was opened by <author>. Ask the author, or run it as the operator with GH_SHIM_BYPASS=operator. GitHub received only reads; nothing was written. The agent must change the request.");
    let mut stack = refusal;
    stack["refusal_code"] = json!("stack_pr_not_own");
    stack["code"] = json!("stack_pr_not_own");
    stack["detail"]["number"] = json!(285);
    stack["detail"]["author_login"] = json!("contributor");
    assert_eq!(refusal_explanation(json!({"result": stack})), "Plexus refused the bot write: stack_pr_not_own. 'pr edit' changes only pull requests this repository's bot opened (<bot>); #<n> was opened by <author>. Ask the author, or run it as the operator with GH_SHIM_BYPASS=operator. GitHub received only reads; nothing was written. The agent must change the request.");
}

#[test]
fn refusal_explanation_review_thread_not_own_preserves_not_sent_detail() {
    let refusal = json!({
        "status": "refused",
        "refusal_code": "review_thread_not_own",
        "code": "review_thread_not_own",
        "transmission": "not_sent",
        "retry_same_nonce": false,
        "detail": {
            "number": 285,
            "author_login": "<author>",
            "message": "'resolveReviewThread' works only on pull requests this repository's bot opened (<bot>); #<n> was opened by <author>. Reply to the finding as the bot, then resolve the thread as the operator.",
        },
    });
    assert_eq!(refusal_explanation(json!({"result": refusal})), "Plexus refused the bot write: review_thread_not_own. 'resolveReviewThread' works only on pull requests this repository's bot opened (<bot>); #<n> was opened by <author>. Reply to the finding as the bot, then resolve the thread as the operator. Re-run with GH_SHIM_BYPASS=operator; the shim records an operator-attributed audit line. Nothing reached GitHub. The agent must change the request.");
    assert_eq!(refusal_explanation(json!({"result": {
        "status": "refused", "refusal_code": "review_thread_not_own", "retry_same_nonce": false,
    }})), "Plexus refused the bot write: review_thread_not_own. The pull request was not opened by this bot. Re-run with GH_SHIM_BYPASS=operator; the shim records an operator-attributed audit line. GitHub received only reads; nothing was written. The agent must change the request.");
    assert_eq!(refusal_text("AFT", "review_thread_not_own", &RefusalFacts::default(), None), "AFT refused the bot write: review_thread_not_own. The pull request was not opened by this bot. GitHub received only reads; nothing was written. The agent must change the request.");
}

#[test]
fn refusal_explanation_bare_pr_edit_not_own_keeps_generic_fallback() {
    assert_eq!(refusal_explanation(json!({"result": {
        "status": "refused", "refusal_code": "pr_edit_not_own", "retry_same_nonce": false,
    }})), "Plexus refused the bot write: pr_edit_not_own. The pull request was not opened by this bot. GitHub received only reads; nothing was written. The agent must change the request.");
}

#[test]
fn refusal_explanation_read_only_gates_do_not_warn_unless_steps_were_sent() {
    for (code, explanation) in [
        (
            "pr_edit_not_own",
            "The pull request was not opened by this bot.",
        ),
        (
            "issue_edit_not_own",
            "The issue was not opened by this bot.",
        ),
        (
            "stack_pr_not_own",
            "A stacked pull request was not opened by this bot.",
        ),
        (
            "comment_author_mismatch",
            "The comment was not written by the expected bot.",
        ),
        (
            "agent_repository_conflict",
            "The GitHub target does not match the bound repository.",
        ),
        ("not_present", "The GitHub target was not found."),
        (
            "pre_dispatch_read_incomplete{reason: page_bound}",
            "The GitHub read exceeded its page limit.",
        ),
    ] {
        let mut refusal =
            json!({"status": "refused", "refusal_code": code, "retry_same_nonce": false});
        assert_eq!(refusal_explanation(json!({"result": refusal.clone()})), format!("Plexus refused the bot write: {code}. {explanation} GitHub received only reads; nothing was written. The agent must change the request."));
        refusal["legs_sent"] = json!(["comment"]);
        refusal["transmission"] = json!("not_sent");
        refusal["retry_same_nonce"] = json!(true);
        assert_eq!(refusal_explanation(json!({"result": refusal})), format!("Plexus refused the bot write: {code}. {explanation} GitHub received a request. Already-sent write steps: comment. The agent must change the request. Check GitHub before rerunning; a rerun may repeat the steps that were sent."));
    }
}

#[test]
fn refusal_explanation_ambiguous_read_failures_keep_conservative_warning() {
    for (code, explanation) in [
        (
            "pre_dispatch_read_incomplete{reason: invalid_response}",
            "The GitHub read response could not be used.",
        ),
        (
            "pre_dispatch_read_incomplete{reason: lease_expired}",
            "The GitHub read did not finish.",
        ),
    ] {
        assert_eq!(refusal_explanation(json!({"result": {
            "status": "refused", "refusal_code": code, "retry_same_nonce": false,
        }})), format!("Plexus refused the bot write: {code}. {explanation} Earlier reads or writes may have reached GitHub. Check GitHub before rerunning; a rerun may repeat the steps that were sent."));
    }
}

#[test]
fn non_retryable_posted_steps_are_reported_as_partially_applied() {
    for retry in [None, Some(false)] {
        let mut refusal = json!({"status": "refused", "refusal_code": "transport_not_sent", "legs_sent": ["comment"]});
        if let Some(retry) = retry {
            refusal["retry_same_nonce"] = json!(retry);
        }
        let Reply::Completed { result, .. } = parse_reply(&ok_envelope(json!({"result": refusal})))
        else {
            panic!("expected posted-work report");
        };
        assert_eq!(
            result,
            json!({"status": "partial_posted", "posted_legs": ["comment"], "refusal_code": "transport_not_sent", "scope_role": null})
        );
        let Err(outcome @ RouteOutcome::PartiallyApplied(_)) = render_completed(&result) else {
            panic!("expected partial-application outcome");
        };
        let RouteOutcome::PartiallyApplied(ref text) = outcome else {
            unreachable!()
        };
        assert_eq!(text, "Posted as the bot: [\"comment\"].\nThe rest of this GitHub write did not finish (transport_not_sent). Check GitHub before trying again.\n");
        let temp = tempfile::tempdir().unwrap();
        let paths = StatePaths::from_root(temp.path().join("state"));
        let binding = AgentBinding {
            repo: "cortexkit/aft".into(),
            agent_id: "alfonso-aft".into(),
        };
        assert_eq!(
            super::super::governed_outcome_status(&paths, &binding, TEST_NOW, outcome),
            1
        );
    }
}

#[test]
fn posted_step_names_are_validated_even_when_same_nonce_retry_is_allowed() {
    for retry in [None, Some(false), Some(true)] {
        for invalid in [Value::Null, json!(""), json!(7)] {
            let mut refusal = json!({"status": "refused", "refusal_code": "transport_not_sent", "legs_sent": [invalid]});
            if let Some(retry) = retry {
                refusal["retry_same_nonce"] = json!(retry);
            }
            assert_eq!(parse_reply(&ok_envelope(json!({"result": refusal}))), Reply::Malformed("plexus reported posted legs without valid action names; check GitHub before retrying".into()));
        }
    }
}

#[test]
fn an_unknown_write_outcome_from_plexus_says_to_check_before_retrying() {
    let path = std::path::Path::new(crate::test_support::manifest_dir()).join(
        "fixtures/gh_shim/plexus-contract/replies-contract/pr-create-vendor-500-outcome-unknown.json",
    );
    let vector: Value = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
    let Reply::Refused {
        code,
        stage,
        message,
        facts,
        ..
    } = parse_reply(&ok_envelope(vector["reply"].clone()))
    else {
        panic!("an unknown outcome is not a completed or unreadable reply");
    };
    assert_ne!(stage, PLEXUS_REPLY_STAGE);
    let RouteOutcome::OutcomeUndetermined(text) = daemon_refusal(&code, &stage, &message, &facts)
    else {
        panic!("an unknown outcome must not read as a refusal");
    };
    assert!(
        text.contains("the bot write may have executed; check before retrying"),
        "{text}"
    );
}

#[test]
fn refusal_explanation_never_sent_terminal() {
    assert_eq!(refusal_explanation(json!({"result": {
        "status": "refused", "refusal_code": "approval_denied", "retry_same_nonce": false,
    }})), "Plexus refused the bot write: approval_denied. Approval for this write was denied. Nothing reached GitHub. An operator must fix the setup, grants, or policy.");
}

#[test]
fn refusal_explanation_maybe_sent() {
    assert_eq!(refusal_explanation(json!({"result": {
        "status": "refused", "refusal_code": "transport_not_sent", "retry_same_nonce": false,
    }})), "Plexus refused the bot write: transport_not_sent. The current step was not sent. Earlier reads or writes may have reached GitHub. An operator must fix the setup, grants, or policy. Check GitHub before rerunning; a rerun may repeat the steps that were sent.");
}

#[test]
fn refusal_explanation_retry_safe_module_error_does_not_authorize_automatic_retry() {
    let reply = json!({"error": {
        "code": "request_deadline_exceeded", "retry_same_nonce": true, "transmission": "not_sent",
    }});
    assert_eq!(refusal_explanation(reply.clone()), "Plexus refused the bot write: request_deadline_exceeded. The request deadline expired before dispatch. Nothing reached GitHub. Rerunning the command is safe.");
    assert_eq!(refusal_text("Plexus", "request_deadline_exceeded", &RefusalFacts::from_reply(&reply["error"]), Some(30000)), "Plexus refused the bot write: request_deadline_exceeded. The request deadline expired before dispatch. Nothing reached GitHub. The relay's 30000 ms budget cannot fit another retry. Rerunning the command is safe.");
    assert!(matches!(
        parse_reply(&ok_envelope(reply.clone())),
        Reply::ModuleRefused { .. }
    ));
    let live = crate::gh_shim_ticket::ScopedTicket::issue("ses-module-refusal", "call-mr", "/p");
    let harness = harness(ticket_gated(vec![
        json!({
            "op": BOT_REQUEST_OPERATION, "status": "ok", "data": reply,
        }),
        plexus_completed(),
    ]));
    assert_eq!(
        dispatch_comment(&harness, live.value(), "hello"),
        (REFUSAL_EXIT_STATUS, false)
    );
    let sent = nonces(&harness);
    assert_eq!(
        sent.len(),
        1,
        "not_sent is safety metadata, not a retry policy"
    );
    let terminal = self::harness(ticket_gated(vec![
        json!({
            "op": BOT_REQUEST_OPERATION, "status": "ok", "data": {"error": {
                "code": "request_deadline_exceeded", "retry_same_nonce": false,
            }},
        }),
        plexus_completed(),
    ]));
    assert_eq!(
        dispatch_comment(&terminal, live.value(), "hello"),
        (OUTCOME_UNKNOWN_EXIT_STATUS, false)
    );
    assert_eq!(nonces(&terminal).len(), 1);
}

#[test]
fn refusal_explanation_nonce_in_flight_warns_about_rerunning() {
    assert_eq!(refusal_explanation(json!({"result": {
        "status": "refused", "refusal_code": "nonce_in_flight", "retry_same_nonce": true,
    }})), "Plexus refused the bot write: nonce_in_flight. Another worker is still handling this request nonce. Earlier reads or writes may have reached GitHub. Check GitHub before rerunning; a rerun may repeat the steps that were sent.");
    assert_eq!(refusal_explanation(json!({"result": {
        "status": "refused", "refusal_code": "nonce_in_flight", "retry_same_nonce": false,
    }})), "Plexus refused the bot write: nonce_in_flight. Another worker is still handling this request nonce. Earlier reads or writes may have reached GitHub. Check GitHub before rerunning; a rerun may repeat the steps that were sent.");
}

#[test]
fn refusal_explanation_missing_retry_field_warns_about_rerunning() {
    assert_eq!(refusal_explanation(json!({"result": {
        "status": "refused", "refusal_code": "nonce_in_flight",
    }})), "Plexus refused the bot write: nonce_in_flight. Another worker is still handling this request nonce. Earlier reads or writes may have reached GitHub. Check GitHub before rerunning; a rerun may repeat the steps that were sent.");
}

#[test]
fn refusal_explanation_relay_originated_identity_conflict() {
    let RouteOutcome::RelayRefusal { code, text } = daemon_refusal(
        "agent_identity_conflict",
        "scope",
        "scope mismatch",
        &RefusalFacts::default(),
    ) else {
        panic!("expected AFT refusal");
    };
    assert_eq!(code, "agent_identity_conflict");
    assert_eq!(text, "AFT refused the bot write: agent_identity_conflict. The repository is bound to another agent's bot. Nothing reached GitHub. The agent must change the request.");
}

#[test]
fn refusal_explanation_forwarded_plexus_gate_keeps_its_origin() {
    let RouteOutcome::RelayRefusal { code, text } = daemon_refusal(
        "scope_not_synced",
        "plexus",
        "scope not ready",
        &RefusalFacts::default(),
    ) else {
        panic!("expected forwarded refusal");
    };
    assert_eq!(code, "scope_not_synced");
    assert_eq!(text, "Plexus refused the bot write: scope_not_synced. The agent's scope has not synced yet. Earlier reads or writes may have reached GitHub. An operator must fix the setup, grants, or policy. Check GitHub before rerunning; a rerun may repeat the steps that were sent.");
}

#[test]
fn refusal_explanation_unknown_code_warns_about_rerunning_for_all_retry_metadata() {
    for (retry, expected) in [
        (Value::Null, "Plexus refused the bot write: future_code. This shim does not recognize the refusal code. Whether anything reached GitHub is unknown. Check GitHub before rerunning."),
        (json!(true), "Plexus refused the bot write: future_code. This shim does not recognize the refusal code. Whether anything reached GitHub is unknown. Check GitHub before rerunning."),
        (json!(false), "Plexus refused the bot write: future_code. This shim does not recognize the refusal code. Whether anything reached GitHub is unknown. Check GitHub before rerunning."),
    ] {
        assert_eq!(refusal_explanation(json!({"result": {
            "status": "refused", "refusal_code": "future_code", "retry_same_nonce": retry,
        }})), expected);
    }
}

/// As Plexus recorded it, and once more after an earlier step went out.
#[test]
fn a_permission_the_person_has_not_given_names_no_operator() {
    let recorded: Value = serde_json::from_str(include_str!(
        "../fixtures/gh_shim/bot-permission-not-given-v1/bot-request.json"
    ))
    .unwrap();
    let sentence = "Plexus refused the bot write: bot_permission_not_given. Your GitHub bot doesn't have the permission for this yet (github.actions.run.rerun on org/repo). The person gives it on an approval card.";
    let mut reply = recorded["reply"].clone();
    assert_eq!(
        refusal_explanation(reply.clone()),
        format!("{sentence} Nothing reached GitHub.")
    );
    let result = reply["result"].as_object_mut().unwrap();
    result.remove("transmission");
    result.insert("legs_sent".into(), json!(["issue.comment"]));
    let after_a_step = refusal_explanation(reply);
    assert!(after_a_step.starts_with(sentence), "{after_a_step}");
    assert!(!after_a_step.contains("Nothing"), "{after_a_step}");
}

#[test]
fn a_bot_whose_app_lacks_the_repository_is_told_in_the_services_words() {
    let recorded: Value = serde_json::from_str(include_str!(
        "../fixtures/gh_shim/bot-permission-not-given-v1/scope-unavailable-bot-request.json"
    ))
    .unwrap();
    let sentence = recorded["reply"]["result"]["detail"]["message"]
        .as_str()
        .unwrap();
    assert_eq!(
        refusal_explanation(recorded["reply"].clone()),
        format!("Plexus refused the bot write: bot_permission_not_given. {sentence} Nothing reached GitHub.")
    );
}

/// The answers about labels as Plexus recorded them (`github-issue-labels-v1`).
#[test]
fn a_refused_label_is_told_in_the_services_words_and_never_repeated() {
    let recorded: Value = serde_json::from_str(include_str!(
        "../fixtures/gh_shim/github-issue-labels-v1/issue-label-replies.json"
    ))
    .unwrap();
    for (case, code) in [
        ("issue-label-not-found", "label_not_found"),
        ("issue-labels-not-readable", "labels_not_readable"),
        ("issue-label-edit-not-own", "issue_edit_not_own"),
        ("issue-label-pr-not-own", "issue_edit_not_own"),
    ] {
        let reply = &recorded[case]["reply"];
        assert_eq!(reply["result"]["code"], code, "{case}");
        let sentence = reply["result"]["detail"]["message"].as_str().unwrap();
        let shown = refusal_explanation(reply.clone());
        assert!(shown.contains(sentence), "{case}: {shown}");
        assert!(!shown.contains("does not recognize"), "{case}: {shown}");
        assert!(matches!(classify_code(code), CodeClass::Terminal), "{case}");
    }
}

#[test]
fn refusal_explanation_names_already_sent_steps() {
    assert_eq!(refusal_explanation(json!({"result": {
        "status": "refused", "refusal_code": "transport_not_sent", "retry_same_nonce": true,
        "legs_sent": ["comment", "close"], "transmission": "not_sent",
    }})), "Plexus refused the bot write: transport_not_sent. The current step was not sent. GitHub received a request. Already-sent write steps: comment, close. An operator must fix the setup, grants, or policy. Check GitHub before rerunning; a rerun may repeat the steps that were sent.");
    let facts = RefusalFacts::from_reply(
        &json!({"retry_same_nonce": true, "legs_sent": ["comment", "close"]}),
    );
    assert_eq!(refusal_text("Plexus", "transport_not_sent", &facts, Some(30000)), "Plexus refused the bot write: transport_not_sent. The current step was not sent. GitHub received a request. Already-sent write steps: comment, close. An operator must fix the setup, grants, or policy. The relay's 30000 ms budget cannot fit another retry. Check GitHub before rerunning; a rerun may repeat the steps that were sent.");
}

#[test]
fn refusal_explanation_table_covers_bot_request_codes() {
    // Known refusal codes need a default explanation in addition to any
    // detail-specific entries.
    for code in [
        "agent_grant_absent",
        "agent_grant_excludes_request",
        "agent_handle_unknown",
        "agent_repository_conflict",
        "argument_undeclared",
        "approval_agent_mismatch",
        "approval_denied",
        "approval_expired",
        "call_mode_unsupported",
        "comment_author_mismatch",
        "connector_home_not_held",
        "consent_unavailable",
        "delegating_scope_required",
        "flow_audience_conflict",
        "flow_not_approved",
        "flow_unknown",
        "flow_audience_excludes_repository",
        "flow_audience_mismatch",
        "flow_audience_unavailable",
        "flow_carrier_not_admitted",
        "flow_scope_required",
        "handle_credential_rejected",
        "handle_credential_unresolvable",
        "handle_disabled",
        "invalid_request",
        "module_grant_absent",
        "module_warming",
        "nonce_in_flight",
        "nonce_payload_mismatch",
        "not_present",
        "outcome_unknown",
        "pipeline_denied",
        "policy_blocked",
        "pre_dispatch_read_incomplete",
        "pr_edit_not_own",
        "review_thread_not_own",
        "issue_edit_not_own",
        "pr_head_cross_repository",
        "pull_request_head_moved",
        "pull_request_not_open",
        "probe_unproven",
        "repository_unbound",
        "request_deadline_exceeded",
        "request_field_forbidden",
        "request_kind_unmapped",
        "route_not_bound",
        "run_scope_not_child",
        "scope_ended",
        "delegation_withdrawn",
        "scope_not_synced",
        "scope_unverifiable",
        "secret_input_rejected",
        "stale_authority",
        "stack_pr_not_own",
        "store_failure",
        "transport_not_sent",
        "vendor_rejected",
    ] {
        assert!(
            REFUSAL_EXPLANATIONS
                .iter()
                .any(|(name, selector, ..)| *name == code && selector.is_empty()),
            "missing {code}"
        );
    }
    assert_eq!(refusal_explanation(json!({"result": {
        "status": "refused", "refusal_code": "agent_repository_conflict", "retry_same_nonce": false,
    }})), "Plexus refused the bot write: agent_repository_conflict. The GitHub target does not match the bound repository. GitHub received only reads; nothing was written. The agent must change the request.");
    assert_eq!(refusal_explanation(json!({"result": {
        "status": "refused", "refusal_code": "pr_head_cross_repository", "retry_same_nonce": false,
    }})), "Plexus refused the bot write: pr_head_cross_repository. The pull request head is outside the bound repository. Nothing reached GitHub. The agent must change the request.");
    for status in [429, 503] {
        let code = format!("vendor_rejected{{status: {status}}}");
        assert_eq!(refusal_explanation(json!({"result": {
            "status": "refused", "refusal_code": code, "retry_same_nonce": true,
        }})), format!("Plexus refused the bot write: {code}. GitHub rejected the request. GitHub received a request. Check GitHub before rerunning; a rerun may repeat the steps that were sent."));
    }
    for denial in [
        "RecipientArgumentInvalid",
        "ArgumentUndeclared, field: body",
        "ResourceFilter(MissingRequiredFilter)",
        "ResourceFilter(ValueNotAllowed)",
        "ResourceFilter(WriteFiltersAbsent)",
    ] {
        let code = format!("pipeline_denied{{gate: G10, denial: {denial}}}");
        assert_eq!(refusal_explanation(json!({"result": {
            "status": "refused", "refusal_code": code, "retry_same_nonce": false,
        }})), format!("Plexus refused the bot write: {code}. A permission or service check stopped the current step. Earlier reads or writes may have reached GitHub. The agent must change the request. Check GitHub before rerunning; a rerun may repeat the steps that were sent."));
    }
}

#[test]
fn plexus_bot_request_digest_reply_vectors() {
    let matching: Value = serde_json::from_str(include_str!(
        "../fixtures/test-vectors/plexus-action-digest-replies/bot-request-matching.json"
    ))
    .unwrap();
    assert_eq!(
        parse_reply(&ok_envelope(matching["reply"].clone())),
        Reply::Completed {
            result: json!({"id":123}),
            generation: Some(1)
        }
    );
    let mismatching: Value = serde_json::from_str(include_str!(
        "../fixtures/test-vectors/plexus-action-digest-replies/bot-request-mismatching.json"
    ))
    .unwrap();
    let reply = &mismatching["reply"];
    assert_eq!(refusal_explanation(reply.clone()), "Plexus refused the bot write: action_digest_unsupported. This request action or shape is not supported. Nothing reached GitHub. An operator must fix the setup, grants, or policy.");

    let ticket = crate::gh_shim_ticket::ScopedTicket::issue("ses-digest", "call-digest", "/p");
    let harness = harness(ticket_gated(vec![
        json!({"op":BOT_REQUEST_OPERATION,"status":"ok","data":reply}),
        plexus_completed(),
    ]));
    assert_eq!(
        dispatch_comment(&harness, ticket.value(), "verified"),
        (REFUSAL_EXIT_STATUS, false)
    );
    assert_eq!(nonces(&harness).len(), 1, "a mismatch is not a downgrade");
}

#[test]
fn digest_mismatch_uses_existing_unsupported_action_text() {
    let code = crate::gh_shim_relay::ACTION_DIGEST_UNSUPPORTED;
    let facts =
        RefusalFacts::from_reply(&json!({"transmission":"not_sent", "retry_same_nonce": false}));
    let text = refusal_text("Plexus", code, &facts, None);
    assert!(
        text.contains("This request action or shape is not supported. Nothing reached GitHub."),
        "{text}"
    );
    assert!(
        text.contains("An operator must fix the setup, grants, or policy."),
        "{text}"
    );
    assert!(!text.contains("Rerunning"), "{text}");
}

/// Every refusal code in the vendored Plexus reply vectors has its own
/// explanation. Without one the shim falls back to saying it doesn't know the
/// code and that whether anything reached GitHub is unknown, even when the
/// vector shows nothing was written. The merge-queue codes shipped that way.
#[test]
fn every_vendored_plexus_refusal_code_has_an_explanation() {
    fn codes(value: &Value, found: &mut std::collections::BTreeSet<String>) {
        match value {
            Value::Object(map) => {
                if let Some(Value::String(code)) = map.get("refusal_code") {
                    found.insert(code.split('{').next().unwrap().trim().to_string());
                }
                map.values().for_each(|value| codes(value, found));
            }
            Value::Array(items) => items.iter().for_each(|value| codes(value, found)),
            _ => {}
        }
    }
    let dir = std::path::Path::new(crate::test_support::manifest_dir())
        .join("fixtures/gh_shim/plexus-contract/replies-contract");
    let mut found = std::collections::BTreeSet::new();
    let mut files = 0;
    for entry in std::fs::read_dir(&dir).unwrap() {
        let path = entry.unwrap().path();
        if path.extension().is_some_and(|ext| ext == "json") {
            files += 1;
            let vector: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
            codes(&vector, &mut found);
        }
    }
    assert!(
        files > 0 && !found.is_empty(),
        "no vendored reply vectors found in {dir:?}"
    );
    for code in &found {
        assert!(
            REFUSAL_EXPLANATIONS
                .iter()
                .any(|(name, selector, ..)| name == code && selector.is_empty()),
            "vendored Plexus refusal code {code} has no explanation row"
        );
    }
}

#[test]
fn approved_refusal_table_wording_is_pinned_byte_for_byte() {
    const UNSENT_AGENT: &str = " Nothing reached GitHub. The agent must change the request.";
    const UNSENT_OPERATOR: &str =
        " Nothing reached GitHub. An operator must fix the setup, grants, or policy.";
    const UNSENT_TRANSIENT: &str = " Nothing reached GitHub. Rerunning the command is safe.";
    const READS_AGENT: &str =
        " GitHub received only reads; nothing was written. The agent must change the request.";
    // Review-thread refusals also name the operator bypass after the explanation.
    const READS_REVIEW_THREAD_AGENT: &str =
        " Re-run with GH_SHIM_BYPASS=operator; the shim records an operator-attributed audit line. GitHub received only reads; nothing was written. The agent must change the request.";
    const MAYBE_AGENT: &str = " Earlier reads or writes may have reached GitHub. The agent must change the request. Check GitHub before rerunning; a rerun may repeat the steps that were sent.";
    const MAYBE_OPERATOR: &str = " Earlier reads or writes may have reached GitHub. An operator must fix the setup, grants, or policy. Check GitHub before rerunning; a rerun may repeat the steps that were sent.";
    const MAYBE_TRANSIENT: &str = " Earlier reads or writes may have reached GitHub. Check GitHub before rerunning; a rerun may repeat the steps that were sent.";
    const RECEIVED_AGENT: &str = " GitHub received a request. The agent must change the request. Check GitHub before rerunning; a rerun may repeat the steps that were sent.";
    const RECEIVED_OPERATOR: &str = " GitHub received a request. An operator must fix the setup, grants, or policy. Check GitHub before rerunning; a rerun may repeat the steps that were sent.";
    const RECEIVED_TRANSIENT: &str = " GitHub received a request. Check GitHub before rerunning; a rerun may repeat the steps that were sent.";

    // These literals are the approved output contract, not values read from the
    // production table. Keep a case for every default and detail-specific row.
    let cases = [
        ("Plexus", "agent_grant_absent", "The agent has no grant for this write.", MAYBE_OPERATOR),
        ("Plexus", "agent_grant_excludes_request", "The agent's grant does not cover this request.", UNSENT_OPERATOR),
        ("Plexus", "agent_handle_unknown", "The agent's GitHub bot handle is unknown.", UNSENT_OPERATOR),
        ("Plexus", "agent_repository_conflict{claimed_agent: alfonso-aft, bound_agent: alfonso-plexus}", "This command speaks as agent alfonso-aft, but the repository is bound to agent alfonso-plexus.", UNSENT_OPERATOR),
        ("Plexus", "agent_repository_conflict", "The GitHub target does not match the bound repository.", READS_AGENT),
        ("Plexus", "argument_undeclared", "The request contains an unsupported identity field.", UNSENT_AGENT),
        ("Plexus", "approval_agent_mismatch", "The approval belongs to another agent.", UNSENT_AGENT),
        ("Plexus", "approval_denied", "Approval for this write was denied.", UNSENT_OPERATOR),
        ("Plexus", "approval_expired", "The approval has expired.", UNSENT_AGENT),
        ("Plexus", "call_mode_unsupported", "This call mode cannot make bot writes.", UNSENT_AGENT),
        ("Plexus", "comment_author_mismatch", "The comment was not written by the expected bot.", READS_AGENT),
        ("Plexus", "connector_home_not_held", "This machine does not hold permission to send GitHub requests.", UNSENT_OPERATOR),
        ("Plexus", "consent_unavailable", "This flow cannot answer the required consent prompt.", UNSENT_OPERATOR),
        ("Plexus", "delegating_scope_required", "The route has no scope authorized to act as an agent.", UNSENT_AGENT),
        ("Plexus", "flow_audience_conflict", "The flow's approved repository sets conflict.", UNSENT_OPERATOR),
        ("Plexus", "flow_not_approved", "The flow is not approved.", UNSENT_OPERATOR),
        ("Plexus", "flow_unknown", "The flow is unknown.", UNSENT_OPERATOR),
        ("Plexus", "flow_audience_excludes_repository", "The repository is outside the flow's approved set.", UNSENT_AGENT),
        ("Plexus", "flow_audience_mismatch", "The flow requires a matching agent-scoped route.", UNSENT_AGENT),
        ("Plexus", "flow_audience_unavailable", "The flow's approved repository set could not be read.", UNSENT_OPERATOR),
        ("Plexus", "flow_carrier_not_admitted", "This caller is not allowed to carry flow requests.", UNSENT_AGENT),
        ("Plexus", "flow_scope_required", "The route has no required flow scope.", UNSENT_AGENT),
        ("Plexus", "handle_credential_rejected", "GitHub rejected the bot's credential.", RECEIVED_OPERATOR),
        ("Plexus", "handle_credential_unresolvable{class: transient}", "The bot's credential is temporarily unavailable.", MAYBE_TRANSIENT),
        ("Plexus", "handle_credential_unresolvable", "The bot's credential could not be loaded.", MAYBE_OPERATOR),
        ("Plexus", "handle_disabled", "The bot handle is disabled.", UNSENT_OPERATOR),
        ("Plexus", "invalid_request", "The request has an invalid field or shape.", UNSENT_AGENT),
        ("Plexus", "module_grant_absent", "The calling module has no grant for this write.", MAYBE_OPERATOR),
        ("Plexus", "module_warming", "The module is still starting.", UNSENT_TRANSIENT),
        ("Plexus", "nonce_in_flight", "Another worker is still handling this request nonce.", MAYBE_TRANSIENT),
        ("Plexus", "nonce_payload_mismatch", "This nonce already belongs to a different request.", MAYBE_AGENT),
        ("Plexus", "not_present", "The GitHub target was not found.", READS_AGENT),
        ("Plexus", "outcome_unknown", "The GitHub read outcome is unknown.", MAYBE_OPERATOR),
        ("Plexus", "pipeline_denied{gate: G10, denial: RecipientArgumentInvalid}", "A permission or service check stopped the current step.", MAYBE_AGENT),
        ("Plexus", "pipeline_denied{gate: G10, denial: ArgumentUndeclared, field: body}", "A permission or service check stopped the current step.", MAYBE_AGENT),
        ("Plexus", "pipeline_denied{gate: G10, denial: ResourceFilter(MissingRequiredFilter)}", "A permission or service check stopped the current step.", MAYBE_AGENT),
        ("Plexus", "pipeline_denied{gate: G10, denial: ResourceFilter(ValueNotAllowed)}", "A permission or service check stopped the current step.", MAYBE_AGENT),
        ("Plexus", "pipeline_denied{gate: G10, denial: ResourceFilter(WriteFiltersAbsent)}", "A permission or service check stopped the current step.", MAYBE_AGENT),
        ("Plexus", "pipeline_denied", "A permission or service check stopped the current step.", MAYBE_OPERATOR),
        ("Plexus", "policy_blocked", "Policy blocks this write.", UNSENT_OPERATOR),
        ("Plexus", "pre_dispatch_read_incomplete{reason: page_bound}", "The GitHub read exceeded its page limit.", READS_AGENT),
        ("Plexus", "pre_dispatch_read_incomplete{reason: invalid_response}", "The GitHub read response could not be used.", MAYBE_TRANSIENT),
        ("Plexus", "pre_dispatch_read_incomplete", "The GitHub read did not finish.", MAYBE_TRANSIENT),
        ("Plexus", "pr_edit_not_own", "The pull request was not opened by this bot.", READS_AGENT),
        ("Plexus", "review_thread_not_own", "The pull request was not opened by this bot.", READS_REVIEW_THREAD_AGENT),
        ("Plexus", "issue_edit_not_own", "The issue was not opened by this bot.", READS_AGENT),
        ("Plexus", "pr_head_cross_repository", "The pull request head is outside the bound repository.", UNSENT_AGENT),
        ("Plexus", "pull_request_head_moved", "The pull request's head changed after the commit given with --match-head-commit; read its current head and enqueue again with that commit.", READS_AGENT),
        ("Plexus", "pull_request_not_open", "The pull request is closed or merged, so it can't join or leave the merge queue.", READS_AGENT),
        ("Plexus", "probe_unproven", "The bot handle has not passed its proof check.", UNSENT_OPERATOR),
        ("Plexus", "repository_unbound", "The repository has no bot binding.", MAYBE_OPERATOR),
        ("Plexus", "request_deadline_exceeded", "The request deadline expired before dispatch.", UNSENT_TRANSIENT),
        ("Plexus", "request_field_forbidden", "The request contains a forbidden field.", UNSENT_AGENT),
        ("Plexus", "request_kind_unmapped", "This request action or shape is not supported.", UNSENT_AGENT),
        ("Plexus", "route_not_bound", "The route is not bound to GitHub.", UNSENT_OPERATOR),
        ("Plexus", "run_from_a_fork", "This run's code comes from a fork, so a bot can't repeat it. A person has to repeat it on GitHub.", " GitHub received only reads; nothing was written."),
        ("Plexus", "run_scope_not_child", "The run scope is not a live child of the route scope.", MAYBE_AGENT),
        ("Plexus", "scope_ended", "The agent's route scope has ended.", MAYBE_OPERATOR),
        ("Plexus", "delegation_withdrawn", "Permission to act as this agent was withdrawn.", MAYBE_OPERATOR),
        ("Plexus", "scope_not_synced", "The agent's scope has not synced yet.", MAYBE_OPERATOR),
        ("Plexus", "scope_unverifiable", "The agent's scope could not be verified.", MAYBE_OPERATOR),
        ("Plexus", "secret_input_rejected", "The request contains credential material that is not allowed here.", UNSENT_AGENT),
        ("Plexus", "stale_authority{dimension: expected_handle}", "The expected bot handle has changed.", UNSENT_AGENT),
        ("Plexus", "stale_authority{dimension: expected_binding}", "The expected repository binding has changed.", UNSENT_AGENT),
        ("Plexus", "stale_authority{dimension: residence}", "CortexKit can't tell right now on which computer this Fonso lives. This usually ends by itself; try again in a few minutes.", UNSENT_TRANSIENT),
        ("Plexus", "stale_authority{dimension: authorization_snapshot_stale}", "The bot's permissions changed while this write was checked.", MAYBE_TRANSIENT),
        ("Plexus", "stale_authority{dimension: grant_hash_mismatch}", "The bot's permissions changed while this write was checked.", MAYBE_TRANSIENT),
        ("Plexus", "stale_authority{dimension: reservation_expired}", "The check of this write took too long.", MAYBE_TRANSIENT),
        ("Plexus", "stale_authority", "The write's authorization changed or expired.", MAYBE_OPERATOR),
        ("Plexus", "stack_pr_not_own", "A stacked pull request was not opened by this bot.", READS_AGENT),
        ("Plexus", "store_failure", "Request storage failed.", MAYBE_OPERATOR),
        ("Plexus", "transport_not_sent", "The current step was not sent.", MAYBE_OPERATOR),
        ("Plexus", "vendor_rejected{status: 429}", "GitHub rejected the request.", RECEIVED_TRANSIENT),
        ("Plexus", "vendor_rejected{status: 503}", "GitHub rejected the request.", RECEIVED_TRANSIENT),
        ("Plexus", "vendor_rejected", "GitHub rejected the request.", RECEIVED_AGENT),
        ("AFT", "agent_identity_conflict", "The repository is bound to another agent's bot.", UNSENT_AGENT),
        ("AFT", "bot_write_requires_scope", "This session has no agent scope for bot writes.", UNSENT_OPERATOR),
        ("AFT", "ticket_unknown", "This command's agent session ticket is no longer live.", UNSENT_AGENT),
        ("AFT", "untrusted_principal", "Only first-party callers may relay bot writes.", UNSENT_OPERATOR),
    ];
    assert_eq!(cases.len(), REFUSAL_EXPLANATIONS.len());
    for ((origin, code, explanation, suffix), (name, _, _, _, _)) in
        cases.into_iter().zip(REFUSAL_EXPLANATIONS)
    {
        assert_eq!(code.split('{').next().unwrap(), *name, "golden row order");
        assert_eq!(
            refusal_text(origin, code, &RefusalFacts::default(), None),
            format!("{origin} refused the bot write: {code}. {explanation}{suffix}"),
            "{code}",
        );
    }
}

fn ok_envelope(reply: Value) -> Vec<u8> {
    serde_json::to_vec(&json!({"op": BOT_REQUEST_OPERATION, "status": "ok", "data": reply}))
        .unwrap()
}

fn completed(result: Option<Value>) -> Value {
    let mut inner = json!({"status": "completed"});
    if let Some(result) = result {
        inner["result"] = result;
    }
    json!({"repo_binding_generation": 1, "result": inner})
}

fn rendered(reply: Value) -> String {
    let Reply::Completed { result, generation } = parse_reply(&ok_envelope(reply)) else {
        panic!("not a completed reply");
    };
    assert_eq!(generation, Some(1));
    render_completed(&result).unwrap()
}

#[test]
fn completed_replies_render_every_plexus_shape() {
    // Today's reply carries only a status.
    assert_eq!(rendered(completed(None)), "completed\n");
    // Speech verbs return the new comment or issue URL, printed like gh.
    assert_eq!(
        rendered(completed(Some(json!({
            "url": "https://github.com/org/repo/issues/42#issuecomment-7",
            "id": 7,
        })))),
        "https://github.com/org/repo/issues/42#issuecomment-7\n"
    );
    // Own-issue edits and labels return the issue's URL and id.
    assert_eq!(
        rendered(completed(Some(
            json!({"url": "https://github.com/org/repo/issues/42", "id": 42})
        ))),
        "https://github.com/org/repo/issues/42\n"
    );
    // Close and reopen return the state they applied.
    assert_eq!(
        rendered(completed(Some(
            json!({"state": "closed", "state_reason": "not_planned"})
        ))),
        "closed\nnot_planned\n"
    );
    assert_eq!(
        rendered(completed(Some(json!({"state": "open"})))),
        "open\n"
    );
    // A close or reopen that posted a comment prints the state, then the
    // comment's URL.
    assert_eq!(
        rendered(completed(Some(json!({
            "state": "closed",
            "state_reason": "completed",
            "comment": {"url": "https://github.com/org/repo/issues/42#issuecomment-9", "id": 9},
        })))),
        "closed\ncompleted\nhttps://github.com/org/repo/issues/42#issuecomment-9\n"
    );
    // Any field GitHub did not return is omitted: a comment without a URL
    // prints only the state, and a reply with only an id still renders.
    assert_eq!(
        rendered(completed(Some(
            json!({"state": "open", "comment": {"id": 3}})
        ))),
        "open\n"
    );
    assert_eq!(rendered(completed(Some(json!({"id": 5})))), "id: 5\n");
    // Reactions return their id and content, rendered in plexus's order.
    assert_eq!(
        rendered(completed(Some(json!({"id": 99, "content": "eyes"})))),
        "id: 99\ncontent: \"eyes\"\n"
    );
    // Plexus's own reaction golden, captured from a real facade run.
    let golden: Value =
        serde_json::from_str(include_str!("../fixtures/plexus/seen-marker-reaction.json")).unwrap();
    assert_eq!(
        rendered(golden["success"].clone()),
        "content: \"eyes\"\nid: 701\n"
    );
    // A tool-call wrapper around the same reply is unwrapped first.
    let wrapped = json!({
        "content": [{"type": "text", "text": completed(Some(json!({"url": "https://x/1"}))).to_string()}],
    });
    assert_eq!(rendered(wrapped), "https://x/1\n");
}

#[test]
fn issue_and_pr_creation_replies_print_only_the_url_like_gh() {
    for url in [
        "https://github.com/org/repo/issues/42",
        "https://github.com/org/repo/pull/43",
    ] {
        assert_eq!(
            rendered(completed(Some(
                json!({"url": url, "id": 7, "number": 42, "title": "Title"})
            ))),
            format!("{url}\n")
        );
    }
}

#[test]
fn daemon_and_plexus_refusals_decode_with_their_stage() {
    let plexus = parse_reply(&ok_envelope(json!({
        "repo_binding_generation": 4,
        "result": {"status": "refused", "refusal_code": "repository_unbound"},
    })));
    assert_eq!(
        plexus,
        Reply::Refused {
            code: "repository_unbound".to_string(),
            stage: PLEXUS_REPLY_STAGE.to_string(),
            message: String::new(),
            generation: Some(4),
            facts: RefusalFacts::default(),
        }
    );
    let daemon = serde_json::to_vec(&json!({
        "op": BOT_REQUEST_OPERATION,
        "status": "error",
        "data": {"refusal_code": "assertion_session_unknown", "stage": "mint", "message": "m"},
    }))
    .unwrap();
    assert!(matches!(
        parse_reply(&daemon),
        Reply::Refused { ref code, ref stage, .. } if code == "assertion_session_unknown" && stage == "mint"
    ));
    assert!(matches!(
        daemon_refusal("assertion_session_unknown", "mint", "", &RefusalFacts::default()),
        RouteOutcome::RelayRefusal { ref text, .. } if text.contains("prefrontal refused to mint")
    ));
    assert!(matches!(
        daemon_refusal("ticket_absent", "ticket", "", &RefusalFacts::default()),
        RouteOutcome::NoAgentSession
    ));
}

#[test]
fn vendored_reply_contract_handles_every_native_plexus_outcome() {
    let vectors = super::super::plexus_contract_judge::load_reply_vectors();
    assert_eq!(vectors.len(), 29);
    for vector in vectors {
        let name = vector["name"].as_str().unwrap();
        let reply = &vector["reply"];
        let result = &reply["result"];
        let generation = reply["repo_binding_generation"].as_u64();
        let expected = match result["status"].as_str().unwrap() {
            "refused" => Reply::Refused {
                code: result["refusal_code"].as_str().unwrap().to_string(),
                stage: PLEXUS_REPLY_STAGE.to_string(),
                message: String::new(),
                generation,
                facts: RefusalFacts {
                    retry_same_nonce: result.get("retry_same_nonce").and_then(Value::as_bool),
                    legs_sent: result
                        .get("legs_sent")
                        .and_then(Value::as_array)
                        .cloned()
                        .unwrap_or_default(),
                    not_sent: result["transmission"] == "not_sent",
                    detail_message: result
                        .pointer("/detail/message")
                        .and_then(Value::as_str)
                        .map(str::to_owned),
                    comment: result.get("comment").cloned(),
                },
            },
            "completed" => Reply::Completed {
                generation,
                result: result["result"].clone(),
            },
            "outcome_unknown" => {
                let live = crate::gh_shim_ticket::ScopedTicket::issue("ses-outcome-pr", name, "/p");
                let harness = harness(ticket_gated(vec![
                    json!({"op": BOT_REQUEST_OPERATION, "status": "ok", "data": reply}),
                    plexus_completed(),
                ]));
                assert_eq!(
                    dispatch_pr_create(&harness, live.value()),
                    (87, false),
                    "{name}"
                );
                assert_eq!(nonces(&harness).len(), 1, "{name}: resent the bot write");
                continue;
            }
            status => panic!("{name}: untested reply status {status}"),
        };
        let parsed = parse_reply(&ok_envelope(reply.clone()));
        assert_eq!(parsed, expected, "{name}");
        if let Reply::Refused {
            code, stage, facts, ..
        } = &parsed
        {
            if stage == PLEXUS_REPLY_STAGE {
                if let Some(message) = result.pointer("/detail/message").and_then(Value::as_str) {
                    assert!(
                        plexus_refusal_text(code, facts).starts_with(&format!(
                            "Plexus refused the bot write: {code}. {message}"
                        )),
                        "{name}: producer message changed"
                    );
                }
            }
        }
        if name == "resolve-thread-not-own" {
            let code = result["refusal_code"].as_str().unwrap();
            assert_eq!(result["transmission"], "not_sent");
            assert_eq!(classify_code(code), CodeClass::Unknown);
            let Reply::Refused { facts, .. } = parsed else {
                panic!("expected refusal");
            };
            assert_eq!(plexus_refusal_text(code, &facts),
                "Plexus refused the bot write: review_thread_not_own. 'resolveReviewThread' works only on pull requests this repository's bot opened (app-fixture[bot]); #7 was opened by octocat. Reply to the finding as the bot, then resolve the thread as the operator. Re-run with GH_SHIM_BYPASS=operator; the shim records an operator-attributed audit line. Nothing reached GitHub. The agent must change the request.");
        }
    }
}

#[test]
fn bot_write_requires_scope_is_an_aft_refusal_with_the_governance_exit() {
    let refusal = json!({
        "op": BOT_REQUEST_OPERATION,
        "status": "error",
        "data": {"refusal_code": "bot_write_requires_scope", "stage": "scope", "message": "unscoped route"},
    });
    let Reply::Refused {
        code,
        stage,
        message,
        ..
    } = parse_reply(&serde_json::to_vec(&refusal).unwrap())
    else {
        panic!("not a daemon refusal");
    };
    let RouteOutcome::RelayRefusal { code, text } =
        daemon_refusal(&code, &stage, &message, &RefusalFacts::default())
    else {
        panic!("not a governance refusal");
    };
    assert_eq!(code, "bot_write_requires_scope");
    assert_eq!(text, "AFT refused the bot write: bot_write_requires_scope. This session has no agent scope for bot writes. Nothing reached GitHub. An operator must fix the setup, grants, or policy.");
    let live = crate::gh_shim_ticket::ScopedTicket::issue("ses-unscoped", "call-unscoped", "/p");
    let harness = harness(ticket_gated(vec![refusal]));
    let (status, upstream) = dispatch_comment(&harness, live.value(), "hello");
    assert_eq!(status, REFUSAL_EXIT_STATUS);
    assert!(!upstream);
    assert_eq!(nonces(&harness).len(), 1);
    assert_eq!(
        super::super::seam_state(&harness.paths)
            .last_seam_refusal
            .unwrap()
            .code,
        "bot_write_requires_scope"
    );
}

// ---------------------------------------------------------------------------
// A fake AFT daemon that serves the relay operations over real subc framing.

type Handler = Arc<dyn Fn(&Value) -> Value + Send + Sync>;

pub(in crate::gh_shim) struct FakeRelayDaemon {
    port: u16,
    key: Vec<u8>,
    daemon_id: [u8; subc_transport::DAEMON_ID_LEN],
    shutdown_tx: Option<tokio::sync::oneshot::Sender<()>>,
    server: Option<std::thread::JoinHandle<()>>,
    /// Every relay request body the daemon received, in order.
    pub(in crate::gh_shim) requests: Arc<Mutex<Vec<Value>>>,
    pub(in crate::gh_shim) connections: Arc<Mutex<usize>>,
    /// The body of every `catalog.list` request.
    pub(in crate::gh_shim) catalog_lists: Arc<Mutex<Vec<Value>>>,
    /// Answer `catalog.list` with every module, whichever one the client names,
    /// as an older daemon does.
    pub(in crate::gh_shim) whole_lists_only: Arc<std::sync::atomic::AtomicBool>,
}

fn control_flags() -> Flags {
    Flags::new(false, Priority::Passive, false)
}

/// AFT, and another module that offers the same operations and `gh.route`. It
/// must neither be taken for AFT nor be asked for when a command only needs AFT.
fn catalog_modules() -> Value {
    let module = |id: &str, operations: Value| {
        json!({
            "module_id": id,
            "module_version": "0.0.0",
            "roles": [{
                "role": "management_surface",
                "operations": operations,
                "config_schema": {},
                "observability": [],
                "identity_scope": []
            }],
            "control_ops": []
        })
    };
    let relay = [
        json!({"name": BOT_REQUEST_OPERATION, "kind": "mutate"}),
        json!({"name": BINDINGS_READ_OPERATION, "kind": "query"}),
    ];
    json!([
        module(
            "other",
            json!([relay[0], relay[1], {"name": "gh.route", "kind": "mutate"}])
        ),
        module("aft", json!(relay)),
    ])
}

impl FakeRelayDaemon {
    /// `handler` answers each relay request (the whole `{op, params}` body)
    /// with the management reply envelope.
    pub(in crate::gh_shim) fn spawn(handler: Handler) -> Self {
        Self::spawn_with_frame_choice(Arc::new(move |body| (false, handler(body))))
    }

    /// `handler` returns `(is_error_frame, body)` per channel-42 relay request:
    /// when `is_error_frame` is true the reply is a subc `Error` frame carrying
    /// `body` (`ErrorBody` JSON); otherwise a `Response` with `body`.
    pub(in crate::gh_shim) fn spawn_with_frame_choice(
        handler: Arc<dyn Fn(&Value) -> (bool, Value) + Send + Sync>,
    ) -> Self {
        Self::spawn_inner(handler)
    }

    fn spawn_inner(handler: Arc<dyn Fn(&Value) -> (bool, Value) + Send + Sync>) -> Self {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let port = listener.local_addr().unwrap().port();
        let key = vec![0x42; subc_transport::KEY_LEN];
        let daemon_id = [0x24; subc_transport::DAEMON_ID_LEN];
        let (shutdown_tx, mut shutdown_rx) = tokio::sync::oneshot::channel::<()>();
        let requests = Arc::new(Mutex::new(Vec::new()));
        let connections = Arc::new(Mutex::new(0));
        let server_requests = Arc::clone(&requests);
        let server_connections = Arc::clone(&connections);
        let catalog_lists = Arc::new(Mutex::new(Vec::new()));
        let whole_lists_only = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let server_catalog = (Arc::clone(&catalog_lists), Arc::clone(&whole_lists_only));
        let server_key = key.clone();
        let server = std::thread::spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            runtime.block_on(async move {
                let listener = tokio::net::TcpListener::from_std(listener).unwrap();
                loop {
                    tokio::select! {
                        _ = &mut shutdown_rx => break,
                        accepted = listener.accept() => {
                            let Ok((mut stream, _)) = accepted else { break };
                            *server_connections.lock().unwrap() += 1;
                            let key = server_key.clone();
                            let handler = Arc::clone(&handler);
                            let requests = Arc::clone(&server_requests);
                            let (catalog_lists, whole_lists_only) = server_catalog.clone();
                            tokio::spawn(async move {
                                if subc_transport::authenticate_server(
                                    &mut stream, &key, &daemon_id, "0.39.0", Duration::from_secs(30),
                                ).await.is_err() {
                                    return;
                                }
                                while let Ok(Some(frame)) = crate::subc_fake::read_frame(&mut stream).await {
                                    let reply = match frame.header.ty {
                                        FrameType::Hello => Frame::build(
                                            FrameType::HelloAck, control_flags(), 0, 0, frame.header.corr,
                                            serde_json::to_vec(&ModuleHelloAckBody {
                                                negotiated_ver: PROTOCOL_VERSION,
                                                subc_ops: Vec::new(),
                                                subc_capabilities: Vec::new(),
                                                storage: None,
                                                machine_id: None,
                                                resume_token: None,
                                            }).unwrap(),
                                        ).unwrap(),
                                        FrameType::Request => {
                                            let body: Value = serde_json::from_slice(&frame.body).unwrap_or(Value::Null);
                                            let mut reply_type = FrameType::Response;
                                            let response = match body.get("op").and_then(Value::as_str) {
                                                Some("catalog.list") => {
                                                    catalog_lists.lock().unwrap().push(body.clone());
                                                    let modules = catalog_modules();
                                                    if whole_lists_only.load(std::sync::atomic::Ordering::SeqCst) {
                                                        crate::subc_fake::old_catalog_reply(1, &modules)
                                                    } else {
                                                        crate::subc_fake::catalog_reply(&body, 1, &modules)
                                                    }
                                                }
                                                Some("route.open") => json!({"op": "route.open", "route_channel": 42, "route_epoch": 1}),
                                                Some("route.close") => json!({"op": "route.close"}),
                                                _ if frame.header.channel == 42 => {
                                                    requests.lock().unwrap().push(body.clone());
                                                    // A null reply means "stay silent".
                                                    let (is_error, reply) = handler(&body);
                                                    if reply.is_null() {
                                                        continue;
                                                    }
                                                    if is_error {
                                                        reply_type = FrameType::Error;
                                                    }
                                                    reply
                                                }
                                                _ => continue,
                                            };
                                            Frame::build_with_version(
                                                frame.header.ver, reply_type, frame.header.flags,
                                                frame.header.channel, frame.header.epoch, frame.header.corr,
                                                serde_json::to_vec(&response).unwrap(),
                                            ).unwrap()
                                        }
                                        _ => continue,
                                    };
                                    if subc_transport::write_frame(&mut stream, &reply).await.is_err() {
                                        break;
                                    }
                                }
                            });
                        }
                    }
                }
            });
        });
        Self {
            port,
            key,
            daemon_id,
            shutdown_tx: Some(shutdown_tx),
            server: Some(server),
            requests,
            connections,
            catalog_lists,
            whole_lists_only,
        }
    }

    /// The modules that the `catalog.list` requests so far named.
    pub(in crate::gh_shim) fn listed_for(&self) -> Vec<Option<String>> {
        self.catalog_lists
            .lock()
            .unwrap()
            .iter()
            .map(|body| body["module_id"].as_str().map(str::to_owned))
            .collect()
    }

    pub(in crate::gh_shim) fn write_connection_file(&self, path: &Path) {
        connection_file::write_atomic(
            path,
            &ConnectionInfo {
                schema: SCHEMA_VERSION,
                wire_version: Some(PROTOCOL_VERSION),
                endpoints: vec![Endpoint {
                    host: "127.0.0.1".to_string(),
                    port: self.port,
                }],
                key: self.key.clone(),
                daemon_id: self.daemon_id,
                pid: std::process::id(),
                // Project-free route.open requires daemon 0.39+ in the real SDK.
                daemon_ver: "0.39.0".to_string(),
            },
        )
        .unwrap();
    }

    fn bot_requests(&self) -> Vec<Value> {
        self.requests
            .lock()
            .unwrap()
            .iter()
            .filter(|body| body["op"] == BOT_REQUEST_OPERATION)
            .cloned()
            .collect()
    }
}

impl Drop for FakeRelayDaemon {
    fn drop(&mut self) {
        if let Some(tx) = self.shutdown_tx.take() {
            let _ = tx.send(());
        }
        let _ = std::net::TcpStream::connect(("127.0.0.1", self.port));
        if let Some(server) = self.server.take() {
            let _ = server.join();
        }
    }
}

const TEST_NOW: u64 = 1_790_000_000;

fn v12_manifest() -> Manifest {
    serde_json::from_str(include_str!("../fixtures/gh_shim/v12-manifest.json")).unwrap()
}

fn bindings_ok() -> Value {
    json!({"op": BINDINGS_READ_OPERATION, "status": "ok", "data": {"result": {
        "repo_binding_generation": 1,
        "bindings": [{"repository": "cortexkit/aft", "app_handle_id": "h", "agent_id": "alfonso-aft"}],
    }}})
}

fn plexus_refused(code: &str) -> Value {
    json!({"op": BOT_REQUEST_OPERATION, "status": "ok", "data": {
        "repo_binding_generation": 1,
        "result": {"status": "refused", "refusal_code": code},
    }})
}

fn plexus_completed() -> Value {
    json!({"op": BOT_REQUEST_OPERATION, "status": "ok", "data": {
        "repo_binding_generation": 1,
        "result": {"status": "completed", "result": {"url": "https://github.com/cortexkit/aft/issues/42#issuecomment-1", "id": 1}},
    }})
}

/// A handler that behaves like the real daemon for the ticket gate: it
/// redeems the ticket against this process's ticket registry and refuses an
/// unknown one, then answers bot requests from `script` in order.
fn ticket_gated(script: Vec<Value>) -> Handler {
    let script = Mutex::new(VecDeque::from(script));
    Arc::new(move |body: &Value| {
        let operation = body["op"].as_str().unwrap_or_default();
        let ticket = body["params"]["ticket"].as_str().unwrap_or_default();
        if crate::gh_shim_ticket::redeem(ticket).is_none() {
            return json!({"op": operation, "status": "error", "data": {
                "refusal_code": "ticket_unknown", "stage": "ticket", "message": "not live",
            }});
        }
        if operation == BINDINGS_READ_OPERATION {
            return bindings_ok();
        }
        script
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or_else(plexus_completed)
    })
}

struct Harness {
    _temp: tempfile::TempDir,
    daemon: FakeRelayDaemon,
    paths: StatePaths,
    connection_file: std::path::PathBuf,
}

fn harness(handler: Handler) -> Harness {
    let temp = tempfile::tempdir().unwrap();
    let daemon = FakeRelayDaemon::spawn(handler);
    let connection_file = temp.path().join("subc-connection.json");
    daemon.write_connection_file(&connection_file);
    Harness {
        paths: StatePaths::from_root(temp.path().join("state")),
        _temp: temp,
        daemon,
        connection_file,
    }
}

fn comment_args(body: &str) -> Vec<OsString> {
    [
        "issue",
        "comment",
        "42",
        "-R",
        "cortexkit/aft",
        "--body",
        body,
    ]
    .iter()
    .map(OsString::from)
    .collect()
}

/// Run a governed `gh issue comment` through dispatch with `ticket`, and
/// report the exit status and whether upstream `gh` was reached.
fn dispatch_comment(harness: &Harness, ticket: Option<&str>, body: &str) -> (i32, bool) {
    let manifest = v12_manifest();
    let args = comment_args(body);
    let classification = classify(&args, &manifest, "macos");
    assert!(matches!(classification, Classification::Governed { .. }));
    let rung = RungDetermination::r3(
        TEST_NOW,
        manifest.manifest_version,
        &RungRecordProvenance {
            image_path: "/opt/cortexkit/aft-gh-shim".to_string(),
            version: "test".to_string(),
            repo_key: "cortexkit/aft".to_string(),
        },
    )
    .record;
    let binding = AgentBinding {
        repo: "cortexkit/aft".to_string(),
        agent_id: "alfonso-aft".to_string(),
    };
    let mut upstream_reached = false;
    let status = dispatch_r3_with_relay_at(
        &args,
        classification,
        &manifest,
        &harness.paths,
        &rung,
        &binding,
        TEST_NOW,
        |_| {
            upstream_reached = true;
            0
        },
        &RelayContext {
            worker_broker: None,
            connection_file: Some(harness.connection_file.clone()),
            ticket: ticket.map(str::to_string),
            transient_delays: [Duration::from_millis(1), Duration::from_millis(1)],
            relay_budget: Duration::from_secs(5),
        },
        &harness._temp.path().join("storage"),
    );
    (status, upstream_reached)
}

/// From a worker's session, naming the head agent's session id on the command
/// line and presenting a fabricated ticket (or none), a governed write is
/// refused and upstream `gh` is never reached.
#[test]
fn worker_session_with_typed_head_session_and_fabricated_ticket_is_refused() {
    let head = crate::gh_shim_ticket::ScopedTicket::issue("ses-head", "call-head", "/p");
    assert!(head.value().is_some());
    let harness = harness(ticket_gated(Vec::new()));

    let (status, upstream) = dispatch_comment(
        &harness,
        Some("fedcba9876543210fedcba9876543210"),
        "AFT_SESSION=ses-head --session ses-head",
    );
    assert_eq!(status, REFUSAL_EXIT_STATUS);
    assert!(!upstream, "a governed write reached upstream gh");
    assert!(
        harness.daemon.bot_requests().is_empty(),
        "no bot request was relayed"
    );
    let seam = super::super::seam_state(&harness.paths);
    assert_eq!(seam.last_seam_refusal.unwrap().code, "ticket_unknown");

    // With no ticket at all the daemon is never contacted.
    let connections_before = *harness.daemon.connections.lock().unwrap();
    let (status, upstream) = dispatch_comment(&harness, None, "--session ses-head");
    assert_eq!(status, REFUSAL_EXIT_STATUS);
    assert!(!upstream);
    assert_eq!(
        *harness.daemon.connections.lock().unwrap(),
        connections_before
    );
    assert_eq!(
        RefusalCode::UnboundIdentity.as_str(),
        "gh_shim_unbound_identity"
    );
}

#[test]
fn a_governed_write_asks_the_daemon_for_aft_alone() {
    let live = crate::gh_shim_ticket::ScopedTicket::issue("ses-narrow", "call-narrow", "/p");
    for whole_lists_only in [false, true] {
        let harness = harness(ticket_gated(Vec::new()));
        harness
            .daemon
            .whole_lists_only
            .store(whole_lists_only, std::sync::atomic::Ordering::SeqCst);
        assert_eq!(
            dispatch_comment(&harness, live.value(), "hello"),
            (0, false)
        );
        let asked = harness.daemon.listed_for();
        assert!(!asked.is_empty());
        assert!(
            asked.iter().all(|module| module.as_deref() == Some("aft")),
            "{asked:?}"
        );
    }
}

#[test]
fn a_live_ticket_relays_the_governed_envelope_and_prints_the_url() {
    let live = crate::gh_shim_ticket::ScopedTicket::issue("ses-worker-live", "call-live", "/p");
    let harness = harness(ticket_gated(Vec::new()));
    let (status, upstream) = dispatch_comment(&harness, live.value(), "hello");
    assert_eq!(status, 0);
    assert!(!upstream);
    assert!(
        harness._temp.path().join("storage/aft.db").is_file(),
        "successful relay invalidates reads in the fixture storage"
    );
    let requests = harness.daemon.requests.lock().unwrap().clone();
    // The version check runs first at activation, then the write.
    assert_eq!(requests[0]["op"], BINDINGS_READ_OPERATION);
    assert_eq!(requests[0]["params"]["agent_id"], "alfonso-aft");
    assert!(requests[0]["params"].get("connection_id").is_none());
    let write = &requests[1];
    assert_eq!(write["op"], BOT_REQUEST_OPERATION);
    assert_eq!(write["params"]["ticket"], live.value().unwrap());
    assert_eq!(write["params"]["request"]["operation"], "gh.route");
    assert_eq!(write["params"]["request"]["action"], "issue comment");
    assert_eq!(
        write["params"]["request"]["metadata"]["agent_id"],
        "alfonso-aft"
    );
    assert!(write["params"].get("session").is_none());
}

#[test]
fn session_agent_mismatch_names_manifest_repository_and_known_bot_without_lookup() {
    let live = crate::gh_shim_ticket::ScopedTicket::issue("ses-mismatch", "call-mm", "/p");
    for known_handle in [false, true] {
        let refusal = json!({"op": BOT_REQUEST_OPERATION, "status": "error", "data": {
            "refusal_code": "assertion_session_agent_mismatch", "stage": "mint",
            "message": "residence session ses-mismatch belongs to agent agent_session, not the requested agent agent_bound",
        }});
        let harness = harness(Arc::new(move |body| {
            if known_handle && body["op"] == BINDINGS_READ_OPERATION {
                json!({"op": BINDINGS_READ_OPERATION, "status": "ok", "data": {"result": {
                    "repo_binding_generation": 1, "bindings": [{
                        "repository": "cortexkit/aft", "agent_id": "agent_bound", "app_handle_id": "aft-alfonso[bot]",
                    }],
                }}})
            } else {
                refusal.clone()
            }
        }));
        let mut manifest = v12_manifest();
        manifest
            .bindings
            .insert("cortexkit/aft".into(), "agent_bound".into());
        let binding = AgentBinding {
            repo: "cortexkit/aft".into(),
            agent_id: "agent_bound".into(),
        };
        let args = comment_args("hi");
        let Classification::Governed { tuple, canonical } = classify(&args, &manifest, "macos")
        else {
            panic!("not governed");
        };
        let request = super::super::canonicalize_governed(
            &args,
            &tuple,
            &canonical,
            manifest.manifest_version,
        )
        .unwrap();
        let rung = RungDetermination::r3(
            TEST_NOW,
            manifest.manifest_version,
            &RungRecordProvenance {
                image_path: "/shim".into(),
                version: "test".into(),
                repo_key: "cortexkit/aft".into(),
            },
        )
        .record;
        let outcome = route(
            &harness.paths,
            &rung,
            &binding,
            request,
            TEST_NOW,
            &manifest,
            &RelayContext {
                worker_broker: None,
                connection_file: Some(harness.connection_file.clone()),
                ticket: live.value().map(str::to_string),
                transient_delays: [Duration::from_millis(1); 2],
                relay_budget: Duration::from_secs(5),
            },
        );
        let RouteOutcome::RelayRefusal { code, text } = outcome else {
            panic!("not refused: {outcome:?}");
        };
        let identity = if known_handle {
            "aft-alfonso[bot] (agent_bound)"
        } else {
            "agent_bound"
        };
        assert!(
            text.starts_with(&format!(
                "cortexkit/aft is bound to {identity}; this session is agent_session; "
            )),
            "{text}"
        );
        assert!(text.contains("residence session ses-mismatch belongs to agent agent_session"));
        assert_eq!(code, "assertion_session_agent_mismatch");
        assert_eq!(
            harness.daemon.requests.lock().unwrap().len(),
            if known_handle { 2 } else { 1 },
            "no lookup or retry"
        );
    }
}

#[test]
fn governed_thread_state_confirmations_match_gh_sentences_on_stderr() {
    let live = crate::gh_shim_ticket::ScopedTicket::issue("ses-state-output", "call-so", "/p");
    for (verb, noun, action, state) in [
        ("issue", "issue", "close", "closed"),
        ("issue", "issue", "reopen", "open"),
        ("pr", "pull request", "close", "closed"),
        ("pr", "pull request", "reopen", "open"),
    ] {
        for title in [None, Some("A real title")] {
            let mut result = json!({"state": state, "state_reason": "not_planned", "url": "https://github.com/cortexkit/aft/issues/42", "comment": {"url": "https://github.com/cortexkit/aft/issues/42#issuecomment-9"}});
            if let Some(title) = title {
                result["title"] = json!(title);
            }
            let harness = harness(ticket_gated(vec![
                json!({"op": BOT_REQUEST_OPERATION, "status": "ok", "data": completed(Some(result))}),
            ]));
            let manifest = v12_manifest();
            let mut args = vec![
                OsString::from(verb),
                OsString::from(action),
                OsString::from("42"),
                OsString::from("-R"),
                OsString::from("cortexkit/aft"),
            ];
            if verb == "issue" && action == "close" {
                args.extend([OsString::from("--reason"), OsString::from("not planned")]);
            }
            let Classification::Governed { tuple, canonical } = classify(&args, &manifest, "macos")
            else {
                panic!("not governed");
            };
            let request = super::super::canonicalize_governed(
                &args,
                &tuple,
                &canonical,
                manifest.manifest_version,
            )
            .unwrap();
            let rung = RungDetermination::r3(
                TEST_NOW,
                manifest.manifest_version,
                &RungRecordProvenance {
                    image_path: "/shim".into(),
                    version: "test".into(),
                    repo_key: "cortexkit/aft".into(),
                },
            )
            .record;
            let binding = AgentBinding {
                repo: "cortexkit/aft".into(),
                agent_id: "alfonso-aft".into(),
            };
            let outcome = route(
                &harness.paths,
                &rung,
                &binding,
                request,
                TEST_NOW,
                &manifest,
                &RelayContext {
                    worker_broker: None,
                    connection_file: Some(harness.connection_file.clone()),
                    ticket: live.value().map(str::to_string),
                    transient_delays: [Duration::from_millis(1); 2],
                    relay_budget: Duration::from_secs(5),
                },
            );
            let RouteOutcome::ResultStderr(text) = outcome else {
                panic!("expected gh stderr confirmation, got {outcome:?}");
            };
            let past = if action == "close" {
                "Closed"
            } else {
                "Reopened"
            };
            let suffix = title.map(|title| format!(" ({title})")).unwrap_or_default();
            assert_eq!(text, format!("✓ {past} {noun} cortexkit/aft#42{suffix}\n"));
            assert_eq!(
                harness.daemon.requests.lock().unwrap().len(),
                2,
                "no additional title lookup"
            );
        }
    }
}

fn nonces(harness: &Harness) -> Vec<String> {
    harness
        .daemon
        .bot_requests()
        .iter()
        .map(|body| {
            body["params"]["request_nonce"]
                .as_str()
                .unwrap()
                .to_string()
        })
        .collect()
}

#[derive(Clone, Copy)]
enum WarmingArrival {
    ErrorFrame,
    PlexusBody,
}

struct WarmingIo {
    arrival: WarmingArrival,
    code: &'static str,
    warming_left: std::cell::Cell<usize>,
    warm_operation: &'static str,
    now: std::cell::Cell<Instant>,
    attempts: std::cell::RefCell<Vec<(Duration, Value)>>,
    sleeps: std::cell::RefCell<Vec<Duration>>,
    stand_in_sends: std::cell::RefCell<Vec<Value>>,
}

impl ExchangeIo for WarmingIo {
    fn now(&self) -> Instant {
        self.now.get()
    }

    async fn sleep(&self, delay: Duration) {
        self.sleeps.borrow_mut().push(delay);
        self.now.set(self.now() + delay);
    }

    async fn request(&self, bytes: Vec<u8>, options: CallOptions) -> Result<Vec<u8>, CallError> {
        let body: Value = serde_json::from_slice(&bytes).unwrap();
        if body["op"] == self.warm_operation {
            self.attempts
                .borrow_mut()
                .push((options.timeout, body.clone()));
            if self.warming_left.get() > 0 {
                self.warming_left.set(self.warming_left.get() - 1);
                return match self.arrival {
                    WarmingArrival::ErrorFrame => {
                        // The SDK delivers an Error frame through CallError::Module.
                        let mut error = serde_json::to_value(subc_protocol::ErrorBody::new(
                            self.code,
                            "module is starting",
                        ))
                        .unwrap();
                        error["retryable"] = json!(true);
                        Err(CallError::Module(serde_json::from_value(error).unwrap()))
                    }
                    WarmingArrival::PlexusBody => Ok(serde_json::to_vec(&json!({
                        "op": body["op"], "status": "error", "data": {
                            "refusal_code": self.code, "stage": "plexus",
                            "message": "module is starting", "retryable": true,
                        },
                    }))
                    .unwrap()),
                };
            }
        }
        if body["op"] == BINDINGS_READ_OPERATION {
            return Ok(serde_json::to_vec(&bindings_ok()).unwrap());
        }
        // Only accepted bot requests reach the downstream stand-in.
        assert_eq!(body["op"], BOT_REQUEST_OPERATION);
        self.stand_in_sends.borrow_mut().push(body);
        Ok(serde_json::to_vec(&plexus_completed()).unwrap())
    }
}

struct WarmingRun {
    io: WarmingIo,
    body: Value,
    status: i32,
    refusal: Option<(String, String)>,
    elapsed: Duration,
}

fn run_warming(
    arrival: WarmingArrival,
    warming_replies: usize,
    budget: Duration,
    warm_bindings: bool,
    code: &'static str,
) -> WarmingRun {
    let started = Instant::now();
    let io = WarmingIo {
        arrival,
        code,
        warming_left: std::cell::Cell::new(warming_replies),
        warm_operation: if warm_bindings {
            BINDINGS_READ_OPERATION
        } else {
            BOT_REQUEST_OPERATION
        },
        now: std::cell::Cell::new(started),
        attempts: Default::default(),
        sleeps: Default::default(),
        stand_in_sends: Default::default(),
    };
    let temp = tempfile::tempdir().unwrap();
    let paths = StatePaths::from_root(temp.path().join("state"));
    let manifest = v12_manifest();
    let binding = AgentBinding {
        repo: "cortexkit/aft".into(),
        agent_id: "alfonso-aft".into(),
    };
    let stage = Mutex::new(ProbeStage::Request);
    let timing = Exchange {
        io: &io,
        ticket: "test-ticket",
        stage: &stage,
        started,
        budget,
    };
    let body = json!({"op": BOT_REQUEST_OPERATION, "params": {
        "ticket": "test-ticket", "request_nonce": "same-nonce",
        "request": {"repository": "cortexkit/aft", "action": "issue comment", "body": "hi"},
    }});
    let outcome = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap()
        .block_on(exchange(
            &timing,
            &paths,
            &binding,
            &manifest,
            &body,
            [Duration::from_secs(5), Duration::from_secs(10)],
        ));
    let refusal = match &outcome {
        RouteOutcome::RelayRefusal { code, text } => Some((code.clone(), text.clone())),
        RouteOutcome::Result(_) => None,
        other => panic!("unexpected warming outcome: {other:?}"),
    };
    let status = super::super::governed_outcome_status(&paths, &binding, TEST_NOW, outcome);
    let elapsed = io.now() - started;
    WarmingRun {
        io,
        body,
        status,
        refusal,
        elapsed,
    }
}

fn assert_warming_recovers(arrival: WarmingArrival) {
    for warm_bindings in [false, true] {
        let run = run_warming(
            arrival,
            1,
            Duration::from_secs(30),
            warm_bindings,
            "module_warming",
        );
        assert_eq!(run.status, 0);
        assert_eq!(run.refusal, None);
        assert_eq!(*run.io.sleeps.borrow(), [Duration::from_secs(5)]);
        assert_eq!(run.elapsed, Duration::from_secs(5));
        let attempts = run.io.attempts.borrow();
        assert_eq!(attempts.len(), 2);
        assert_eq!(attempts[0].1, attempts[1].1);
        assert_eq!(attempts[0].0, Duration::from_secs(30));
        assert_eq!(attempts[1].0, Duration::from_secs(25));
        let sent = run.io.stand_in_sends.borrow();
        assert_eq!(
            sent.len(),
            1,
            "warming must refuse before forwarding a write"
        );
        assert_eq!(sent[0], run.body);
        if !warm_bindings {
            assert_eq!(
                attempts[0].1, run.body,
                "retry must keep the whole body and nonce"
            );
        }
    }
}

fn assert_warming_exhausts(arrival: WarmingArrival, expected: &str) {
    for warm_bindings in [false, true] {
        let run = run_warming(
            arrival,
            usize::MAX,
            Duration::from_secs(30),
            warm_bindings,
            "module_warming",
        );
        assert_eq!(run.status, REFUSAL_EXIT_STATUS);
        assert_eq!(
            run.refusal,
            Some(("module_warming".into(), expected.into()))
        );
        assert!(run.io.stand_in_sends.borrow().is_empty());
        assert_eq!(
            *run.io.sleeps.borrow(),
            [Duration::from_secs(5), Duration::from_secs(10)]
        );
        assert_eq!(run.elapsed, Duration::from_secs(15));
        let attempts = run.io.attempts.borrow();
        assert_eq!(attempts.len(), 3);
        for ((timeout, sent), remaining) in attempts.iter().zip([30, 25, 15]) {
            assert_eq!(*timeout, Duration::from_secs(remaining));
            assert_eq!(sent, &attempts[0].1);
        }
        if !warm_bindings {
            assert_eq!(attempts[0].1, run.body);
        }
    }
}

#[test]
fn module_warming_error_frame_then_success_forwards_one_write() {
    assert_warming_recovers(WarmingArrival::ErrorFrame);
}

#[test]
fn module_warming_plexus_body_then_success_forwards_one_write() {
    assert_warming_recovers(WarmingArrival::PlexusBody);
}

#[test]
fn module_warming_error_frame_exhaustion_is_safe_refusal_exit_86() {
    assert_warming_exhausts(WarmingArrival::ErrorFrame, "AFT refused the bot write: module_warming. The module is still starting. Nothing reached GitHub. Rerunning the command is safe.");
}

#[test]
fn module_warming_plexus_body_exhaustion_is_safe_refusal_exit_86() {
    assert_warming_exhausts(WarmingArrival::PlexusBody, "Plexus refused the bot write: module_warming. The module is still starting. Nothing reached GitHub. Rerunning the command is safe.");
}

#[test]
fn module_warming_retry_cannot_extend_the_shared_budget() {
    for arrival in [WarmingArrival::ErrorFrame, WarmingArrival::PlexusBody] {
        let run = run_warming(
            arrival,
            usize::MAX,
            Duration::from_secs(4),
            false,
            "module_warming",
        );
        assert_eq!(run.status, REFUSAL_EXIT_STATUS);
        assert!(run.io.sleeps.borrow().is_empty());
        assert_eq!(run.io.attempts.borrow().len(), 1);
        assert!(run.io.stand_in_sends.borrow().is_empty());
        assert_eq!(run.elapsed, Duration::ZERO);
        let (_, text) = run.refusal.unwrap();
        assert!(text.ends_with("Nothing reached GitHub. Rerunning the command is safe."));
    }
}

#[test]
fn other_retryable_daemon_codes_do_not_gain_not_sent_retries() {
    for arrival in [WarmingArrival::ErrorFrame, WarmingArrival::PlexusBody] {
        let run = run_warming(
            arrival,
            1,
            Duration::from_secs(30),
            false,
            "other_daemon_code",
        );
        assert_eq!(run.status, REFUSAL_EXIT_STATUS);
        assert!(run.io.sleeps.borrow().is_empty());
        assert_eq!(run.io.attempts.borrow().len(), 1);
        assert!(run.io.stand_in_sends.borrow().is_empty());
        let (code, text) = run.refusal.unwrap();
        assert_eq!(code, "other_daemon_code");
        assert!(!text.contains("Nothing reached GitHub"));
        assert!(!text.contains("Rerunning the command is safe"));
    }
}

#[test]
fn transient_refusals_retry_twice_with_the_same_nonce() {
    let live = crate::gh_shim_ticket::ScopedTicket::issue("ses-transient", "call-t", "/p");
    let harness = harness(ticket_gated(vec![
        plexus_refused("nonce_in_flight"),
        plexus_refused("store_failure"),
    ]));
    let (status, _) = dispatch_comment(&harness, live.value(), "hi");
    assert_eq!(status, 0);
    let sent = nonces(&harness);
    assert_eq!(sent.len(), 3);
    assert!(sent.iter().all(|nonce| nonce == &sent[0]), "{sent:?}");

    let exhausted = self::harness(ticket_gated(vec![
        plexus_refused("store_failure"),
        plexus_refused("store_failure"),
        plexus_refused("store_failure"),
        plexus_completed(),
    ]));
    let (status, _) = dispatch_comment(&exhausted, live.value(), "hi");
    assert_eq!(status, REFUSAL_EXIT_STATUS);
    assert_eq!(nonces(&exhausted).len(), 3, "two retries, then refuse");
}

#[test]
fn retry_metadata_resends_the_identical_request_and_succeeds() {
    let live = crate::gh_shim_ticket::ScopedTicket::issue("ses-safe-retry", "call-sr", "/p");
    for code in [
        "transport_not_sent",
        "nonce_in_flight",
        "future_code",
        "outcome_unknown",
    ] {
        let mut refusal = plexus_refused(code);
        refusal["data"]["result"]["retry_same_nonce"] = json!(true);
        refusal["data"]["result"]["legs_sent"] = json!(["comment"]);
        let harness = harness(ticket_gated(vec![refusal, plexus_completed()]));
        assert_eq!(
            dispatch_comment(&harness, live.value(), "hi"),
            (0, false),
            "{code}"
        );
        let sent = harness.daemon.bot_requests();
        assert_eq!(sent.len(), 2, "{code}");
        assert_eq!(
            sent[0], sent[1],
            "{code}: the entire request and nonce must be reused"
        );
        let sent_nonces = nonces(&harness);
        assert_eq!(sent_nonces.len(), 2);
        assert_eq!(sent_nonces[0], sent_nonces[1]);
    }
}

#[test]
fn false_retry_metadata_stops_legacy_transient_resends() {
    let live = crate::gh_shim_ticket::ScopedTicket::issue("ses-terminal-retry", "call-tr", "/p");
    for code in ["nonce_in_flight", "store_failure", "assertion_expired"] {
        let mut refusal = plexus_refused(code);
        refusal["data"]["result"]["retry_same_nonce"] = json!(false);
        let harness = harness(ticket_gated(vec![refusal, plexus_completed()]));
        assert_eq!(
            dispatch_comment(&harness, live.value(), "hi"),
            (REFUSAL_EXIT_STATUS, false),
            "{code}"
        );
        assert_eq!(
            nonces(&harness).len(),
            1,
            "{code}: terminal metadata must stop resends"
        );
    }
}

#[test]
fn assertion_refusals_retry_once_for_a_fresh_mint() {
    let live = crate::gh_shim_ticket::ScopedTicket::issue("ses-remint", "call-r", "/p");
    let harness = harness(ticket_gated(vec![plexus_refused("assertion_expired")]));
    let (status, _) = dispatch_comment(&harness, live.value(), "hi");
    assert_eq!(status, 0);
    let sent = nonces(&harness);
    assert_eq!(sent.len(), 2);
    assert_eq!(sent[0], sent[1]);

    let twice = self::harness(ticket_gated(vec![
        plexus_refused("assertion_not_yet_valid"),
        plexus_refused("assertion_binding_generation_stale"),
    ]));
    let (status, _) = dispatch_comment(&twice, live.value(), "hi");
    assert_eq!(status, REFUSAL_EXIT_STATUS);
    assert_eq!(nonces(&twice).len(), 2);
}

#[test]
fn unknown_result_status_is_outcome_undetermined_and_never_resent() {
    let live = crate::gh_shim_ticket::ScopedTicket::issue("ses-future", "call-future", "/p");
    let reply = json!({"op": BOT_REQUEST_OPERATION, "status": "ok", "data": {
        "result": {"status": "some_future_state"},
    }});
    let harness = harness(ticket_gated(vec![reply]));
    let manifest = v12_manifest();
    let args = comment_args("hi");
    let Classification::Governed {
        tuple, canonical, ..
    } = classify(&args, &manifest, "macos")
    else {
        panic!("not governed");
    };
    let request =
        super::super::canonicalize_governed(&args, &tuple, &canonical, manifest.manifest_version)
            .unwrap();
    let rung = RungDetermination::r3(
        TEST_NOW,
        manifest.manifest_version,
        &RungRecordProvenance {
            image_path: "/opt/cortexkit/aft-gh-shim".to_string(),
            version: "test".to_string(),
            repo_key: "cortexkit/aft".to_string(),
        },
    )
    .record;
    let binding = AgentBinding {
        repo: "cortexkit/aft".to_string(),
        agent_id: "alfonso-aft".to_string(),
    };
    let outcome = route(
        &harness.paths,
        &rung,
        &binding,
        request,
        TEST_NOW,
        &manifest,
        &RelayContext {
            worker_broker: None,
            connection_file: Some(harness.connection_file.clone()),
            ticket: live.value().map(str::to_string),
            transient_delays: [Duration::from_millis(1); 2],
            relay_budget: Duration::from_secs(5),
        },
    );
    assert_eq!(harness.daemon.bot_requests().len(), 1, "never resent");
    let RouteOutcome::OutcomeUndetermined(text) = &outcome else {
        panic!("expected OutcomeUndetermined, got {outcome:?}");
    };
    assert!(text.contains("some_future_state"));
    assert!(text.contains("the bot write may have executed; check before retrying"));
    assert!(text.contains("gh api repos/<owner>/<repo>/issues/<n>/comments"));
    assert_eq!(
        super::super::governed_outcome_status(&harness.paths, &binding, TEST_NOW, outcome),
        OUTCOME_UNKNOWN_EXIT_STATUS
    );
}

/// Send one command through the relay to a daemon that gives this reply, and
/// return the outcome and every request that arrived.
fn route_run_command(raw: &[&str], reply: &Value) -> (RouteOutcome, Vec<Value>) {
    let live = crate::gh_shim_ticket::ScopedTicket::issue("ses-runs", "call-runs", "/p");
    let answer = json!({"op": BOT_REQUEST_OPERATION, "status": "ok", "data": reply});
    let harness = harness(ticket_gated(vec![answer; 3]));
    let list = super::super::command_list::snapshot();
    let manifest = super::super::command_list::from_snapshot(&list).unwrap();
    let args: Vec<OsString> = raw.iter().map(OsString::from).collect();
    let Classification::Governed { tuple, canonical } = classify(&args, &manifest, "linux") else {
        panic!("{raw:?} is not the bot's");
    };
    let request =
        super::super::canonicalize_governed(&args, &tuple, &canonical, manifest.manifest_version)
            .unwrap();
    let outcome = route(
        &harness.paths,
        &super::super::v22_tests::rung(),
        &AgentBinding {
            repo: "org/repo".into(),
            agent_id: "alfonso-aft".into(),
        },
        request,
        TEST_NOW,
        &manifest,
        &RelayContext {
            worker_broker: None,
            connection_file: Some(harness.connection_file.clone()),
            ticket: live.value().map(str::to_string),
            transient_delays: [Duration::from_millis(1); 2],
            relay_budget: Duration::from_secs(5),
        },
    );
    (outcome, harness.daemon.bot_requests())
}

const UNSUPPORTED_REQUEST: &str = "Plexus refused the bot write: action_digest_unsupported. This request action or shape is not supported. Nothing reached GitHub. An operator must fix the setup, grants, or policy.";

/// The command line of a recorded request on a workflow run.
fn run_command_line(request: &Value) -> Vec<String> {
    let text = |value: &Value| {
        value
            .as_str()
            .map_or_else(|| value.to_string(), str::to_string)
    };
    let action = request["action"].as_str().unwrap();
    let mut raw: Vec<String> = action.split(' ').map(str::to_string).collect();
    match action {
        "run cancel" | "run rerun" => {
            match request["target"].get("job_id") {
                Some(job) => raw.push(format!("--job={job}")),
                None => raw.push(text(&request["target"]["run_id"])),
            }
            for (name, _) in request["body"].as_object().into_iter().flatten() {
                raw.push(format!("--{name}"));
            }
        }
        "workflow run" => {
            raw.push(text(&request["target"]["workflow"]));
            raw.extend(["--ref".into(), text(&request["body"]["ref"])]);
            for (name, value) in request["body"]["inputs"].as_object().into_iter().flatten() {
                raw.extend(["-f".into(), format!("{name}={}", text(value))]);
            }
        }
        other => panic!("no command line for {other}"),
    }
    raw.extend(["-R".into(), "org/repo".into()]);
    raw
}

/// Every recorded answer to a request that the shim sends, from the command
/// line to the output. Nothing is sent twice.
#[test]
fn recorded_answers_on_workflow_runs_become_the_output() {
    let samples: Value = serde_json::from_str(include_str!(
        "../fixtures/test-vectors/plexus-bot-request-runs-v1/samples.json"
    ))
    .unwrap();
    let mut kinds = std::collections::BTreeMap::<&str, usize>::new();
    for sample in samples["samples"].as_array().unwrap() {
        let name = sample["name"].as_str().unwrap();
        let request = &sample["request"];
        let result = &sample["reply"]["result"];
        let code = result["refusal_code"].as_str().unwrap_or_default();
        // The shim refuses malformed requests itself (see `actions_runs`).
        if code.starts_with("request_field_forbidden") {
            continue;
        }
        let raw = run_command_line(request);
        let raw: Vec<&str> = raw.iter().map(String::as_str).collect();
        let (outcome, sent) = route_run_command(&raw, &sample["reply"]);
        // Only a read that failed before the write is tried once more.
        let attempts = 1 + usize::from(name == "run-rerun-read-failed");
        assert_eq!(sent.len(), attempts, "{name}");
        for field in ["action", "repository", "target", "body"] {
            assert_eq!(
                sent[0]["params"]["request"].get(field),
                request.get(field),
                "{name}: {field}"
            );
        }
        let kind = match outcome {
            RouteOutcome::Result(text) => {
                match request["action"].as_str().unwrap() {
                    "run cancel" => {
                        let force = if name == "run-cancel-force" {
                            "force "
                        } else {
                            ""
                        };
                        assert_eq!(
                            text,
                            format!("✓ Request to {force}cancel workflow 123 submitted.\n")
                        );
                    }
                    _ => {
                        let url = result["result"]["html_url"].as_str().unwrap_or_default();
                        assert!(text.contains(url), "{name}: {text}");
                    }
                }
                "done"
            }
            RouteOutcome::RelayRefusal { code: shown, text } => {
                assert_eq!(shown, code, "{name}");
                let expected = if code == "run_from_a_fork" {
                    "Plexus refused the bot write: run_from_a_fork. This run's code comes from a fork, so a bot can't repeat it. A person has to repeat it on GitHub. Nothing reached GitHub.".to_string()
                } else if name == "run-rerun-read-failed" {
                    format!("Plexus refused the bot write: {code}. The GitHub read did not finish. Nothing reached GitHub. Rerunning the command is safe.")
                } else {
                    format!("Plexus refused the bot write: {code}. GitHub rejected the request. GitHub received a request. The agent must change the request. Check GitHub before rerunning; a rerun may repeat the steps that were sent.")
                };
                assert_eq!(text, expected, "{name}");
                "refused"
            }
            RouteOutcome::OutcomeUndetermined(_) => {
                assert_eq!(result["status"], "outcome_unknown", "{name}");
                "unknown"
            }
            other => panic!("{name}: {other:?}"),
        };
        *kinds.entry(kind).or_default() += 1;
    }
    assert_eq!(
        kinds.into_iter().collect::<Vec<_>>(),
        [("done", 10), ("refused", 15), ("unknown", 1)]
    );
}

/// A Service Connections from before 24 December 2026 has no rules for these
/// requests. Each command then ends in one refusal. It is not sent again and
/// never runs under the person's login.
#[test]
fn commands_that_service_connections_does_not_know_yet_end_in_one_refusal() {
    // Other tests of this process set the operator bypass.
    let _env_lock = crate::test_env::process_env_lock();
    let _bypass = super::super::v22_tests::EnvGuard::set("GH_SHIM_BYPASS", None);
    let samples: Value = serde_json::from_str(include_str!(
        "../fixtures/test-vectors/plexus-bot-request-runs-v1/samples.json"
    ))
    .unwrap();
    let samples = samples["samples"].as_array().unwrap();
    let unknown = json!({
        "repo_binding_generation": 1,
        "result": {
            "code": "action_digest_unsupported",
            "refusal_code": "action_digest_unsupported",
            "retry_same_nonce": false,
            "retryable": false,
            "status": "refused",
            "transmission": "not_sent"
        }
    });
    let accepted = samples
        .iter()
        .filter(|sample| sample["reply"]["result"]["status"] == "completed");
    let mut commands = 0;
    for sample in accepted {
        commands += 1;
        let live = crate::gh_shim_ticket::ScopedTicket::issue("ses-unknown", "call-unknown", "/p");
        let answer = json!({"op": BOT_REQUEST_OPERATION, "status": "ok", "data": unknown});
        let harness = harness(ticket_gated(vec![answer; 3]));
        let list = super::super::command_list::snapshot();
        let manifest = super::super::command_list::from_snapshot(&list).unwrap();
        let args: Vec<OsString> = run_command_line(&sample["request"])
            .into_iter()
            .map(OsString::from)
            .collect();
        let (_capture, lines) = super::super::capture_refusals_for_test();
        let status = dispatch_r3_with_relay_at(
            &args,
            classify(&args, &manifest, "linux"),
            &manifest,
            &harness.paths,
            &super::super::v22_tests::rung(),
            &AgentBinding {
                repo: "org/repo".into(),
                agent_id: "alfonso-aft".into(),
            },
            TEST_NOW,
            |_| panic!("{args:?} reached the real gh"),
            &RelayContext {
                worker_broker: None,
                connection_file: Some(harness.connection_file.clone()),
                ticket: live.value().map(str::to_string),
                transient_delays: [Duration::from_millis(1); 2],
                relay_budget: Duration::from_secs(5),
            },
            &harness._temp.path().join("storage"),
        );
        assert_eq!(status, REFUSAL_EXIT_STATUS, "{args:?}");
        assert_eq!(nonces(&harness).len(), 1, "{args:?}");
        assert_eq!(
            *lines.lock().unwrap(),
            [format!(
                "gh-shim: gh_shim_seam_refusal: {UNSUPPORTED_REQUEST}"
            )]
        );
    }
    assert_eq!(commands, 10);
}

/// A later Service Connections may name a reason this shim has never seen. It
/// is shown like the known ones.
#[test]
fn an_unknown_reason_of_github_is_shown_as_it_came() {
    for status in [403, 409, 422] {
        let code = format!(
            "vendor_rejected{{status: {status}, errors: [{{\"code\":\"custom\",\"reason\":\"moon_not_full\",\"resource\":\"WorkflowRun\"}}]}}"
        );
        let reply = json!({"repo_binding_generation": 1, "result": {
            "status": "refused", "refusal_code": code, "retry_same_nonce": false,
        }});
        let (outcome, sent) =
            route_run_command(&["run", "cancel", "123", "-R", "org/repo"], &reply);
        assert_eq!(sent.len(), 1);
        let RouteOutcome::RelayRefusal { text, .. } = outcome else {
            panic!("not a refusal: {outcome:?}");
        };
        assert_eq!(text, format!("Plexus refused the bot write: {code}. GitHub rejected the request. GitHub received a request. The agent must change the request. Check GitHub before rerunning; a rerun may repeat the steps that were sent."));
    }
}

#[test]
fn completed_reply_with_inner_result_content_decodes_as_completed() {
    let mut reply = completed(None);
    reply["content"] = json!([{"type": "text", "text": reply["result"].to_string()}]);
    assert_eq!(rendered(reply), "completed\n");
}

#[test]
fn outcome_unknown_is_never_resent_and_exits_87() {
    let live = crate::gh_shim_ticket::ScopedTicket::issue("ses-outcome", "call-o", "/p");
    let harness = harness(ticket_gated(vec![plexus_refused("outcome_unknown")]));
    let (status, upstream) = dispatch_comment(&harness, live.value(), "hi");
    assert_eq!(status, OUTCOME_UNKNOWN_EXIT_STATUS);
    assert!(!upstream);
    assert_eq!(nonces(&harness).len(), 1);
}

struct RefusalRelay {
    now: std::cell::Cell<Instant>,
    attempts: std::cell::RefCell<Vec<(Instant, Duration, Value)>>,
    sleeps: std::cell::RefCell<Vec<Duration>>,
    sleep_overrun: Duration,
    reply: Value,
    recover: bool,
}

impl ExchangeIo for RefusalRelay {
    fn now(&self) -> Instant {
        self.now.get()
    }
    async fn sleep(&self, delay: Duration) {
        self.sleeps.borrow_mut().push(delay);
        self.now.set(self.now() + delay + self.sleep_overrun);
    }
    async fn request(&self, bytes: Vec<u8>, options: CallOptions) -> Result<Vec<u8>, CallError> {
        let body: Value = serde_json::from_slice(&bytes).unwrap();
        if body["op"] == BINDINGS_READ_OPERATION {
            return Ok(serde_json::to_vec(&bindings_ok()).unwrap());
        }
        self.attempts
            .borrow_mut()
            .push((self.now(), options.timeout, body));
        self.now.set(self.now() + Duration::from_millis(100));
        let reply = if self.recover && self.attempts.borrow().len() == 2 {
            plexus_completed()
        } else {
            self.reply.clone()
        };
        Ok(serde_json::to_vec(&reply).unwrap())
    }
}

async fn assert_bot_write_approval_not_sent(vector: &[u8], expected_line: &str) {
    let vector: Value = serde_json::from_slice(vector).unwrap();
    let started = Instant::now();
    let io = RefusalRelay {
        now: std::cell::Cell::new(started),
        attempts: Default::default(),
        sleeps: Default::default(),
        sleep_overrun: Duration::ZERO,
        reply: json!({"op": BOT_REQUEST_OPERATION, "status": "ok", "data": vector["reply"]}),
        recover: false,
    };
    let temp = tempfile::tempdir().unwrap();
    let paths = StatePaths::from_root(temp.path().join("state"));
    let request = &vector["request"];
    let binding = AgentBinding {
        repo: request["repository"].as_str().unwrap().into(),
        agent_id: request["metadata"]["agent_id"].as_str().unwrap().into(),
    };
    let mut manifest = v12_manifest();
    manifest.manifest_version = request["manifest_version"].as_u64().unwrap();
    manifest.bindings = [(binding.repo.clone(), binding.agent_id.clone())].into();
    store_check(
        &paths,
        &BindingsCheck {
            manifest_version: manifest.manifest_version,
            repo_binding_generation: 1,
            handles: Default::default(),
        },
    );
    let stage = Mutex::new(ProbeStage::Request);
    let timing = Exchange {
        io: &io,
        ticket: "test-ticket",
        stage: &stage,
        started,
        budget: Duration::from_secs(5),
    };
    let body = json!({"op": BOT_REQUEST_OPERATION, "params": {
        "ticket": "test-ticket", "request_nonce": "approval-nonce", "request": request,
    }});
    let outcome = exchange(
        &timing,
        &paths,
        &binding,
        &manifest,
        &body,
        [Duration::from_secs(1); 2],
    )
    .await;
    assert_eq!(io.attempts.borrow().len(), 1, "never resend the bot write");
    assert!(io.sleeps.borrow().is_empty(), "never wait to retry");

    let (_capture, lines) = super::super::capture_refusals_for_test();
    let status = super::super::governed_outcome_status(&paths, &binding, TEST_NOW, outcome);
    assert_eq!(
        (status, lines.lock().unwrap().as_slice()),
        (86, &[expected_line.to_string()][..]),
    );
}

#[tokio::test]
async fn bot_write_approval_pending_is_not_sent() {
    assert_bot_write_approval_not_sent(
        include_bytes!("../fixtures/test-vectors/plexus-bot-request-replies-v1/issue-create-pending-approval.json"),
        "gh-shim: gh_shim_seam_refusal: The bot write is waiting for approval. Nothing was sent to GitHub. The person must approve it; don't repeat the command now.",
    )
    .await;
}

#[tokio::test]
async fn bot_write_approval_expired_is_not_sent() {
    assert_bot_write_approval_not_sent(
        include_bytes!("../fixtures/test-vectors/plexus-bot-request-replies-v1/issue-create-approval-expired.json"),
        "gh-shim: gh_shim_seam_refusal: Approval for the bot write expired. Nothing was sent to GitHub. Ask the person for a new approval; don't repeat the command now.",
    )
    .await;
}

#[test]
fn not_sent_pre_reads_retry_only_transient_reasons_once_with_the_same_nonce_and_deadline() {
    let mut cases = Vec::new();
    for reason in ["transport_unknown", "lease_expired"] {
        for (recover, budget_ms, attempts) in [(false, 2000, 2), (true, 2000, 2), (false, 700, 1)] {
            cases.push((
                format!("pre_dispatch_read_incomplete{{reason: {reason}}}"),
                true,
                true,
                recover,
                budget_ms,
                attempts,
                false,
            ));
        }
    }
    for code in [
        "vendor_rejected{status: 404}",
        "vendor_rejected{status: 422}",
        "handle_credential_rejected",
        "pre_dispatch_read_incomplete{reason: invalid_response}",
        "pre_dispatch_read_incomplete{reason: page_bound}",
        "pre_dispatch_read_incomplete{reason: future_reason}",
        "pre_dispatch_read_incomplete",
        "store_failure",
        "outcome_unknown",
    ] {
        cases.push((code.into(), true, true, false, 2000, 1, false));
    }
    cases.push((
        "pre_dispatch_read_incomplete{reason: transport_unknown}".into(),
        true,
        false,
        false,
        2000,
        1,
        false,
    ));
    // A write with outcome_unknown remains indeterminate and never authorizes a resend.
    cases.push(("outcome_unknown".into(), false, false, false, 2000, 1, true));
    for (code, not_sent, retry_safe, recover, budget_ms, expected_attempts, unknown) in cases {
        let mut reply = plexus_refused(&code);
        if not_sent {
            reply["data"]["result"]["transmission"] = json!("not_sent");
            reply["data"]["result"]["retry_same_nonce"] = json!(retry_safe);
        } else {
            reply["data"]["result"] = json!({"status": "outcome_unknown"});
        }
        let started = Instant::now();
        let io = RefusalRelay {
            now: std::cell::Cell::new(started),
            attempts: Default::default(),
            sleeps: Default::default(),
            sleep_overrun: Duration::ZERO,
            reply,
            recover,
        };
        let temp = tempfile::tempdir().unwrap();
        let paths = StatePaths::from_root(temp.path().join("state"));
        let manifest = v12_manifest();
        let binding = AgentBinding {
            repo: "cortexkit/aft".into(),
            agent_id: "alfonso-aft".into(),
        };
        let stage = Mutex::new(ProbeStage::Request);
        let timing = Exchange {
            io: &io,
            ticket: "test-ticket",
            stage: &stage,
            started,
            budget: Duration::from_millis(budget_ms),
        };
        let body =
            json!({"op": BOT_REQUEST_OPERATION, "params": {"request_nonce": "read-retry-nonce"}});
        let outcome = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap()
            .block_on(exchange(
                &timing,
                &paths,
                &binding,
                &manifest,
                &body,
                [Duration::from_millis(600); 2],
            ));
        match outcome {
            RouteOutcome::Result(_) if recover => {}
            RouteOutcome::OutcomeUndetermined(text) if unknown => {
                assert!(text.contains("the bot write may have executed; check before retrying"));
            }
            RouteOutcome::RelayRefusal { code: actual, text } if !recover && !unknown => {
                assert_eq!(actual, code);
                assert!(text.contains("Nothing reached GitHub."), "{text}");
                assert!(!text.contains("outcome unknown"), "{text}");
                if code.contains("transport_unknown") || code.contains("lease_expired") {
                    assert!(text.contains("The GitHub read did not finish."), "{text}");
                }
            }
            other => panic!("{code}: unexpected {other:?}"),
        }
        let attempts = io.attempts.borrow();
        assert_eq!(
            attempts.len(),
            expected_attempts,
            "{code}: recover={recover}, budget={budget_ms}"
        );
        assert_eq!(io.sleeps.borrow().len(), expected_attempts - 1, "{code}");
        for (at, timeout, sent) in attempts.iter() {
            assert_eq!(*at + *timeout, timing.deadline(), "{code}: reset deadline");
            assert_eq!(sent, &body, "{code}: changed request or nonce");
        }
        assert!(io.now() <= timing.deadline());
    }
}

#[test]
fn not_sent_connector_home_refusal_retries_only_when_safe_and_within_the_shared_deadline() {
    let code = "connector_home_not_held";
    let refusal_text = concat!(
        "Plexus refused the bot write: connector_home_not_held. ",
        "This machine does not hold permission to send GitHub requests. ",
        "Nothing reached GitHub. An operator must fix the setup, grants, or policy."
    );
    let short_budget = Duration::from_secs(26);
    let cases = [
        (false, true, short_budget, 0, 1, &[][..]),
        (true, true, short_budget, 0, 2, &[5][..]),
        (true, false, short_budget, 0, 4, &[5, 10, 10][..]),
        // The next backoff fits the production deadline, but would leave less
        // than the minimum write window.
        (true, false, RELAY_BUDGET, 0, 4, &[5, 10, 10][..]),
        // The first backoff fits when scheduled but oversleeps the write window.
        (true, false, RELAY_BUDGET, 35, 1, &[5][..]),
    ];
    for (retry_safe, recover, budget, overrun_secs, expected_attempts, sleep_secs) in cases {
        let mut reply = plexus_refused(code);
        reply["data"]["result"]["transmission"] = json!("not_sent");
        reply["data"]["result"]["retry_same_nonce"] = json!(retry_safe);
        let started = Instant::now();
        let io = RefusalRelay {
            now: std::cell::Cell::new(started),
            attempts: Default::default(),
            sleeps: Default::default(),
            sleep_overrun: Duration::from_secs(overrun_secs),
            reply,
            recover,
        };
        let temp = tempfile::tempdir().unwrap();
        let paths = StatePaths::from_root(temp.path().join("state"));
        let binding = AgentBinding {
            repo: "cortexkit/aft".into(),
            agent_id: "alfonso-aft".into(),
        };
        let stage = Mutex::new(ProbeStage::Request);
        let timing = Exchange {
            io: &io,
            ticket: "test-ticket",
            stage: &stage,
            started,
            budget,
        };
        let body = json!({"op": BOT_REQUEST_OPERATION, "params": {"request_nonce": "connector-home-nonce"}});
        let outcome = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap()
            .block_on(exchange(
                &timing,
                &paths,
                &binding,
                &v12_manifest(),
                &body,
                TRANSIENT_RETRY_DELAYS,
            ));
        match outcome {
            RouteOutcome::Result(_) if retry_safe && recover => {}
            RouteOutcome::RelayRefusal { code: actual, text } if !retry_safe || !recover => {
                assert_eq!(actual, code);
                assert_eq!(text, refusal_text);
            }
            other => panic!("retry_safe={retry_safe}, recover={recover}, budget={budget:?}, overrun={overrun_secs}s: unexpected {other:?}"),
        }
        let attempts = io.attempts.borrow();
        assert_eq!(attempts.len(), expected_attempts);
        let expected_sleeps: Vec<_> = sleep_secs
            .iter()
            .copied()
            .map(Duration::from_secs)
            .collect();
        assert_eq!(*io.sleeps.borrow(), expected_sleeps);
        for (at, timeout, sent) in attempts.iter() {
            assert_eq!(*at + *timeout, timing.deadline(), "reset deadline");
            assert_eq!(sent, &body, "changed request or nonce");
        }
        assert!(io.now() < timing.deadline());
    }
}

#[test]
fn queue_transport_failures_distinguish_not_sent_from_unknown_without_resending() {
    struct FailingIo {
        not_sent: bool,
        attempts: std::cell::Cell<usize>,
        now: Instant,
    }
    impl ExchangeIo for FailingIo {
        fn now(&self) -> Instant {
            self.now
        }
        async fn sleep(&self, _: Duration) {
            panic!("transport failures must not trigger a retry");
        }
        async fn request(&self, bytes: Vec<u8>, _: CallOptions) -> Result<Vec<u8>, CallError> {
            let body: Value = serde_json::from_slice(&bytes).unwrap();
            if body["op"] == BINDINGS_READ_OPERATION {
                return Ok(serde_json::to_vec(&bindings_ok()).unwrap());
            }
            self.attempts.set(self.attempts.get() + 1);
            if self.not_sent {
                Err(CallError::NotSent(Box::new(std::io::Error::other(
                    "pre-send transport failure",
                ))))
            } else {
                Err(CallError::OutcomeUnknown(Box::new(std::io::Error::other(
                    "transport failed after accepting the write",
                ))))
            }
        }
    }
    let manifest = super::super::v23_tests::manifest();
    for (action, argv) in [
        (
            "pr enqueue",
            vec![
                "pr",
                "merge",
                "7",
                "--match-head-commit",
                "0123456789abcdef0123456789abcdef01234567",
                "--repo",
                "cortexkit/aft",
            ],
        ),
        (
            "pr dequeue",
            vec!["pr", "dequeue", "7", "--repo", "cortexkit/aft"],
        ),
    ] {
        let args = argv.iter().map(OsString::from).collect::<Vec<_>>();
        let Classification::Governed { tuple, canonical } = classify(&args, &manifest, "linux")
        else {
            panic!("queue action must be governed");
        };
        assert_eq!(tuple, action);
        let request = super::super::canonicalize_governed_from(
            &args,
            &tuple,
            &canonical,
            23,
            &mut std::io::empty(),
        )
        .unwrap();
        let rung =
            RungDetermination::r1(TEST_NOW, super::super::R1Reason::AbsentOrUnparseable).record;
        let wire = super::super::governed_wire_request(&rung, "alfonso-aft", request);
        assert_eq!(wire["action"], action);
        for not_sent in [true, false] {
            let temp = tempfile::tempdir().unwrap();
            let paths = StatePaths::from_root(temp.path().join("state"));
            let io = FailingIo {
                not_sent,
                attempts: Default::default(),
                now: Instant::now(),
            };
            let stage = Mutex::new(ProbeStage::Request);
            let timing = Exchange {
                io: &io,
                ticket: "test-ticket",
                stage: &stage,
                started: io.now,
                budget: Duration::from_secs(5),
            };
            let binding = AgentBinding {
                repo: "cortexkit/aft".into(),
                agent_id: "alfonso-aft".into(),
            };
            let body = json!({"op": BOT_REQUEST_OPERATION, "params": {"request_nonce": "queue-transport-nonce", "request": wire}});
            let outcome = tokio::runtime::Builder::new_current_thread()
                .build()
                .unwrap()
                .block_on(exchange(
                    &timing,
                    &paths,
                    &binding,
                    &manifest,
                    &body,
                    [Duration::from_millis(1); 2],
                ));
            if not_sent {
                assert!(
                    matches!(outcome, RouteOutcome::GovernanceUnavailable),
                    "{action}: {outcome:?}"
                );
            } else {
                assert!(
                    matches!(outcome, RouteOutcome::OutcomeUnknown { .. }),
                    "{action}: {outcome:?}"
                );
            }
            assert_eq!(io.attempts.get(), 1, "{action}: not_sent={not_sent}");
            assert_eq!(
                super::super::governed_outcome_status(&paths, &binding, TEST_NOW, outcome),
                if not_sent {
                    REFUSAL_EXIT_STATUS
                } else {
                    OUTCOME_UNKNOWN_EXIT_STATUS
                }
            );
        }
    }
}

#[test]
fn terminal_setup_and_unknown_codes_are_not_retried() {
    let live = crate::gh_shim_ticket::ScopedTicket::issue("ses-terminal", "call-x", "/p");
    for code in [
        "repository_unbound",
        "module_grant_absent",
        "agent_repository_conflict{claimed_agent: a, bound_agent: b}",
        "quota_exhausted_v2",
        "scope_not_synced",
        "scope_ended",
        "delegation_withdrawn",
        "scope_unverifiable",
        "agent_identity_conflict",
        "bot_permission_not_given",
    ] {
        let harness = harness(ticket_gated(vec![plexus_refused(code)]));
        let (status, upstream) = dispatch_comment(&harness, live.value(), "hi");
        assert_eq!(status, REFUSAL_EXIT_STATUS, "{code}");
        assert!(!upstream);
        assert_eq!(nonces(&harness).len(), 1, "{code} was retried");
        let seam = super::super::seam_state(&harness.paths);
        assert_eq!(seam.last_seam_refusal.unwrap().code, code);
    }
}

#[test]
fn a_bindings_mismatch_at_activation_refuses_before_any_write() {
    let live = crate::gh_shim_ticket::ScopedTicket::issue("ses-mismatch", "call-mm", "/p");
    let handler: Handler = Arc::new(|body: &Value| {
        if body["op"] == BINDINGS_READ_OPERATION {
            return json!({"op": BINDINGS_READ_OPERATION, "status": "ok", "data": {
                "repo_binding_generation": 2,
                "bindings": [{"repository": "cortexkit/aft", "app_handle_id": "h", "agent_id": "alfonso-other"}],
            }});
        }
        plexus_completed()
    });
    let harness = harness(handler);
    let (status, upstream) = dispatch_comment(&harness, live.value(), "hi");
    assert_eq!(status, REFUSAL_EXIT_STATUS);
    assert!(!upstream);
    assert!(harness.daemon.bot_requests().is_empty());
    let seam = super::super::seam_state(&harness.paths);
    assert_eq!(
        seam.last_seam_refusal.unwrap().code,
        "agent_identity_conflict"
    );
}

#[test]
fn a_changed_binding_generation_triggers_a_new_check() {
    let live = crate::gh_shim_ticket::ScopedTicket::issue("ses-generation", "call-g", "/p");
    let generation = Arc::new(Mutex::new(1_u64));
    let reads = Arc::new(Mutex::new(0_usize));
    let handler_generation = Arc::clone(&generation);
    let handler_reads = Arc::clone(&reads);
    let handler: Handler = Arc::new(move |body: &Value| {
        let current = *handler_generation.lock().unwrap();
        if body["op"] == BINDINGS_READ_OPERATION {
            *handler_reads.lock().unwrap() += 1;
            return json!({"op": BINDINGS_READ_OPERATION, "status": "ok", "data": {
                "repo_binding_generation": current,
                "bindings": [{"repository": "cortexkit/aft", "app_handle_id": "h", "agent_id": "alfonso-aft"}],
            }});
        }
        json!({"op": BOT_REQUEST_OPERATION, "status": "ok", "data": {
            "repo_binding_generation": current,
            "result": {"status": "completed"},
        }})
    });
    let harness = harness(handler);
    assert_eq!(dispatch_comment(&harness, live.value(), "one").0, 0);
    assert_eq!(dispatch_comment(&harness, live.value(), "two").0, 0);
    assert_eq!(
        *reads.lock().unwrap(),
        1,
        "an unchanged generation is not re-read"
    );
    *generation.lock().unwrap() = 2;
    assert_eq!(dispatch_comment(&harness, live.value(), "three").0, 0);
    assert_eq!(
        *reads.lock().unwrap(),
        2,
        "a new generation is checked again"
    );
}

#[test]
fn an_unknown_write_outcome_survives_a_failed_binding_check() {
    let live = crate::gh_shim_ticket::ScopedTicket::issue("ses-unknown", "call-u", "/p");
    let moved = Arc::new(Mutex::new(false));
    let handler_moved = Arc::clone(&moved);
    let handler: Handler = Arc::new(move |body: &Value| {
        let mut moved = handler_moved.lock().unwrap();
        let generation = if *moved { 2 } else { 1 };
        if body["op"] == BINDINGS_READ_OPERATION {
            let agent = if *moved {
                "alfonso-other"
            } else {
                "alfonso-aft"
            };
            return json!({"op": BINDINGS_READ_OPERATION, "status": "ok", "data": {
                "repo_binding_generation": generation,
                "bindings": [{"repository": "cortexkit/aft", "app_handle_id": "h", "agent_id": agent}],
            }});
        }
        // The binding moves while the write is under way.
        *moved = true;
        json!({"op": BOT_REQUEST_OPERATION, "status": "ok", "data": {
            "repo_binding_generation": 2,
            "result": {"status": "outcome_unknown"},
        }})
    });
    let harness = harness(handler);
    let (status, upstream) = dispatch_comment(&harness, live.value(), "hi");
    assert_eq!(status, OUTCOME_UNKNOWN_EXIT_STATUS);
    assert!(!upstream);
    assert_eq!(
        nonces(&harness).len(),
        1,
        "an unknown outcome is never resent"
    );

    // The next write compares the bindings first and is refused before sending.
    let (status, _) = dispatch_comment(&harness, live.value(), "again");
    assert_eq!(status, REFUSAL_EXIT_STATUS);
    assert_eq!(nonces(&harness).len(), 1);
}

#[test]
fn an_unobserved_state_is_resent_three_times_then_reported_as_unknown() {
    let refused = json!({"op": BOT_REQUEST_OPERATION, "status": "ok", "data": {
        "repo_binding_generation": 1,
        "result": {
            "status": "refused",
            "refusal_code": "write_state_not_observed",
            "retry_same_nonce": true,
            "detail": {"message": "The change may still happen."},
            "legs_sent": ["add_issue_comment"],
        },
    }});
    for (refusals, attempts, exit) in [(2, 3, 0), (9, 4, OUTCOME_UNKNOWN_EXIT_STATUS)] {
        let live = crate::gh_shim_ticket::ScopedTicket::issue("ses-unobserved", "call-o", "/p");
        let harness = harness(ticket_gated(vec![refused.clone(); refusals]));
        let (status, upstream) = dispatch_comment(&harness, live.value(), "hi");
        assert_eq!(status, exit, "{refusals} refusals");
        assert!(!upstream);
        let sent = nonces(&harness);
        assert_eq!(sent.len(), attempts, "{refusals} refusals");
        assert!(sent.iter().all(|nonce| *nonce == sent[0]), "{sent:?}");
    }
}

#[test]
fn production_governed_relay_budget_covers_the_post_send_wait() {
    assert_eq!(RELAY_BUDGET, Duration::from_secs(210));
    assert_eq!(MIN_WRITE_DISPATCH_BUDGET, Duration::from_secs(175));
    assert_eq!(READ_RELAY_BUDGET, Duration::from_secs(30));
    if std::env::var_os(REQUEST_TIMEOUT_TEST_ENV).is_none() {
        assert_eq!(RelayContext::from_process().relay_budget, RELAY_BUDGET);
    }
}

#[tokio::test]
async fn write_exchange_allows_the_long_reply_but_binding_reads_remain_short() {
    struct RecordingIo {
        now: Instant,
        timeouts: Mutex<Vec<Duration>>,
    }
    impl ExchangeIo for RecordingIo {
        fn now(&self) -> Instant {
            self.now
        }
        async fn sleep(&self, _: Duration) {
            unreachable!()
        }
        async fn request(&self, _: Vec<u8>, options: CallOptions) -> Result<Vec<u8>, CallError> {
            self.timeouts.lock().unwrap().push(options.timeout);
            Ok(Vec::new())
        }
    }
    let started = Instant::now();
    let io = RecordingIo {
        now: started + Duration::from_secs(10),
        timeouts: Mutex::new(Vec::new()),
    };
    let stage = Mutex::new(ProbeStage::Request);
    let exchange = Exchange {
        io: &io,
        ticket: "ticket",
        stage: &stage,
        started,
        budget: RELAY_BUDGET,
    };
    exchange
        .send(&json!({"op": BINDINGS_READ_OPERATION}))
        .await
        .unwrap();
    exchange
        .send(&json!({"op": BOT_REQUEST_OPERATION}))
        .await
        .unwrap();
    assert_eq!(
        *io.timeouts.lock().unwrap(),
        vec![Duration::from_secs(30), Duration::from_secs(200)]
    );
}

/// A write that gets no reply within the relay budget is an unknown
/// outcome, reported with the budget that actually applied, and never resent.
#[test]
fn a_silent_relay_reports_outcome_unknown_after_the_configured_budget() {
    let live = crate::gh_shim_ticket::ScopedTicket::issue("ses-silent", "call-s", "/p");
    let handler: Handler = Arc::new(|body: &Value| {
        if body["op"] == BINDINGS_READ_OPERATION {
            return bindings_ok();
        }
        Value::Null
    });
    let harness = harness(handler);
    let manifest = v12_manifest();
    let args = comment_args("hi");
    let classification = classify(&args, &manifest, "macos");
    let rung = RungDetermination::r3(
        TEST_NOW,
        manifest.manifest_version,
        &RungRecordProvenance {
            image_path: "/opt/cortexkit/aft-gh-shim".to_string(),
            version: "test".to_string(),
            repo_key: "cortexkit/aft".to_string(),
        },
    )
    .record;
    let binding = AgentBinding {
        repo: "cortexkit/aft".to_string(),
        agent_id: "alfonso-aft".to_string(),
    };
    // The safe bindings read can finish, then a loaded runner can pause before
    // the bot write. Its wait must not decide whether this write gets sent.
    TEST_EXCHANGE_REPLY_DELAY.with(|delay| delay.set(Duration::from_millis(450)));
    USE_TEST_EXCHANGE_CLOCK.with(|clock| clock.set(true));
    let status = dispatch_r3_with_relay_at(
        &args,
        classification,
        &manifest,
        &harness.paths,
        &rung,
        &binding,
        TEST_NOW,
        |_| panic!("reached upstream gh"),
        &RelayContext {
            worker_broker: None,
            connection_file: Some(harness.connection_file.clone()),
            ticket: live.value().map(str::to_string),
            transient_delays: [Duration::from_millis(1); 2],
            relay_budget: Duration::from_millis(400),
        },
        &harness._temp.path().join("storage"),
    );
    USE_TEST_EXCHANGE_CLOCK.with(|clock| clock.set(false));
    TEST_EXCHANGE_REPLY_DELAY.with(|delay| delay.set(Duration::ZERO));
    assert_eq!(status, OUTCOME_UNKNOWN_EXIT_STATUS);
    assert_eq!(harness.daemon.bot_requests().len(), 1, "never resent");
    let probe = super::super::read_last_probe(&harness.paths).expect("last probe");
    assert_eq!(probe.stage, "request");
    assert_eq!(probe.elapsed_ms, 400);
    assert!(super::super::outcome_unknown_text(probe.elapsed_ms).contains("within 400 ms"));
}

/// Run a governed comment through dispatch with explicit relay timing and
/// report the exit status and how long the whole invocation took.
fn dispatch_timed(
    harness: &Harness,
    ticket: Option<&str>,
    transient_delays: [Duration; 2],
    relay_budget: Duration,
) -> (i32, Duration) {
    let manifest = v12_manifest();
    let args = comment_args("hi");
    let classification = classify(&args, &manifest, "macos");
    let rung = RungDetermination::r3(
        TEST_NOW,
        manifest.manifest_version,
        &RungRecordProvenance {
            image_path: "/opt/cortexkit/aft-gh-shim".to_string(),
            version: "test".to_string(),
            repo_key: "cortexkit/aft".to_string(),
        },
    )
    .record;
    let binding = AgentBinding {
        repo: "cortexkit/aft".to_string(),
        agent_id: "alfonso-aft".to_string(),
    };
    let started = std::time::Instant::now();
    let status = dispatch_r3_with_relay_at(
        &args,
        classification,
        &manifest,
        &harness.paths,
        &rung,
        &binding,
        TEST_NOW,
        |_| panic!("reached upstream gh"),
        &RelayContext {
            worker_broker: None,
            connection_file: Some(harness.connection_file.clone()),
            ticket: ticket.map(str::to_string),
            transient_delays,
            relay_budget,
        },
        &harness._temp.path().join("storage"),
    );
    (status, started.elapsed())
}

/// Transient refusals whose retries would outlast the relay budget stop instead
/// of sleeping past it. A delivered refusal names the outcome even when earlier
/// steps were sent, so dispatch reports the refusal exit rather than a timeout.
#[test]
fn transient_retries_stop_inside_the_relay_budget_with_a_named_refusal() {
    struct ClockedRelay {
        now: std::cell::Cell<Instant>,
        attempts: std::cell::RefCell<Vec<(Instant, Duration, Value)>>,
        sleeps: std::cell::RefCell<Vec<Duration>>,
    }

    impl ExchangeIo for ClockedRelay {
        fn now(&self) -> Instant {
            self.now.get()
        }

        async fn sleep(&self, delay: Duration) {
            self.sleeps.borrow_mut().push(delay);
            self.now.set(self.now() + delay);
        }

        async fn request(
            &self,
            bytes: Vec<u8>,
            options: CallOptions,
        ) -> Result<Vec<u8>, CallError> {
            let body: Value = serde_json::from_slice(&bytes).unwrap();
            if body["op"] == BINDINGS_READ_OPERATION {
                return Ok(serde_json::to_vec(&bindings_ok()).unwrap());
            }
            self.attempts
                .borrow_mut()
                .push((self.now(), options.timeout, body));
            self.now.set(self.now() + Duration::from_millis(400));
            Ok(serde_json::to_vec(&plexus_refused("store_failure")).unwrap())
        }
    }

    // Two 400 ms refusals and one 700 ms sleep consume 1500 ms. The second
    // attempt must get only 900 ms, and another 700 ms sleep must not start.
    // The real consumer's timeout enforcement is covered by the silent-retry test.
    let started = Instant::now();
    let budget = Duration::from_secs(2);
    let io = ClockedRelay {
        now: std::cell::Cell::new(started),
        attempts: Default::default(),
        sleeps: Default::default(),
    };
    let temp = tempfile::tempdir().unwrap();
    let paths = StatePaths::from_root(temp.path().join("state"));
    let manifest = v12_manifest();
    let binding = AgentBinding {
        repo: "cortexkit/aft".into(),
        agent_id: "alfonso-aft".into(),
    };
    let stage = Mutex::new(ProbeStage::Request);
    let timing = Exchange {
        io: &io,
        ticket: "test-ticket",
        stage: &stage,
        started,
        budget,
    };
    let body = json!({"op": BOT_REQUEST_OPERATION, "params": {"request_nonce": "same-nonce"}});
    let outcome = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap()
        .block_on(exchange(
            &timing,
            &paths,
            &binding,
            &manifest,
            &body,
            [Duration::from_millis(700); 2],
        ));
    let RouteOutcome::RelayRefusal { code, text } = outcome else {
        panic!("expected a named refusal, got {outcome:?}");
    };
    assert_eq!(code, "store_failure");
    assert!(text.contains("2000 ms budget"));
    assert_eq!(io.now() - started, Duration::from_millis(1500));
    assert_eq!(*io.sleeps.borrow(), [Duration::from_millis(700)]);
    let attempts = io.attempts.borrow();
    assert_eq!(attempts.len(), 2, "the second retry would pass the budget");
    assert_eq!(attempts[0].1, budget);
    assert_eq!(attempts[1].1, Duration::from_millis(900));
    for (sent_at, timeout, sent) in attempts.iter() {
        assert_eq!(
            *sent_at + *timeout,
            timing.deadline(),
            "retry received a fresh budget"
        );
        assert_eq!(sent, &body, "a retry reuses the request nonce");
    }
}

#[test]
fn explicit_retries_reuse_nonce_until_only_the_budget_stops_them() {
    struct ClockedRelay {
        now: std::cell::Cell<Instant>,
        attempts: std::cell::RefCell<Vec<(Duration, Value)>>,
        sleeps: std::cell::RefCell<Vec<Duration>>,
        module_gate_after_first: bool,
    }
    impl ExchangeIo for ClockedRelay {
        fn now(&self) -> Instant {
            self.now.get()
        }
        async fn sleep(&self, delay: Duration) {
            self.sleeps.borrow_mut().push(delay);
            self.now.set(self.now() + delay);
        }
        async fn request(
            &self,
            bytes: Vec<u8>,
            options: CallOptions,
        ) -> Result<Vec<u8>, CallError> {
            let body: Value = serde_json::from_slice(&bytes).unwrap();
            if body["op"] == BINDINGS_READ_OPERATION {
                return Ok(serde_json::to_vec(&bindings_ok()).unwrap());
            }
            self.attempts.borrow_mut().push((options.timeout, body));
            if self.module_gate_after_first && self.attempts.borrow().len() > 1 {
                return Ok(ok_envelope(json!({"error": {
                    "code": "request_deadline_exceeded", "retry_same_nonce": true, "transmission": "not_sent",
                }})));
            }
            let mut refusal = plexus_refused("transport_not_sent");
            refusal["data"]["result"]["retry_same_nonce"] = json!(true);
            refusal["data"]["result"]["legs_sent"] = json!(["comment"]);
            Ok(serde_json::to_vec(&refusal).unwrap())
        }
    }
    let started = Instant::now();
    let io = ClockedRelay {
        now: std::cell::Cell::new(started),
        attempts: Default::default(),
        sleeps: Default::default(),
        module_gate_after_first: false,
    };
    let temp = tempfile::tempdir().unwrap();
    let paths = StatePaths::from_root(temp.path().join("state"));
    let manifest = v12_manifest();
    let binding = AgentBinding {
        repo: "cortexkit/aft".into(),
        agent_id: "alfonso-aft".into(),
    };
    let stage = Mutex::new(ProbeStage::Request);
    let timing = Exchange {
        io: &io,
        ticket: "test-ticket",
        stage: &stage,
        started,
        budget: Duration::from_secs(30),
    };
    let body = json!({"op": BOT_REQUEST_OPERATION, "params": {"request_nonce": "same-nonce"}});
    let outcome = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap()
        .block_on(exchange(
            &timing,
            &paths,
            &binding,
            &manifest,
            &body,
            [Duration::from_secs(5), Duration::from_secs(10)],
        ));
    let RouteOutcome::RelayRefusal { code, text } = outcome else {
        panic!("expected refusal");
    };
    assert_eq!(code, "transport_not_sent");
    assert_eq!(text, "Plexus refused the bot write: transport_not_sent. The current step was not sent. GitHub received a request. Already-sent write steps: comment. An operator must fix the setup, grants, or policy. The relay's 30000 ms budget cannot fit another retry. Check GitHub before rerunning; a rerun may repeat the steps that were sent.");
    assert_eq!(
        *io.sleeps.borrow(),
        [
            Duration::from_secs(5),
            Duration::from_secs(10),
            Duration::from_secs(10)
        ]
    );
    assert_eq!(io.now() - started, Duration::from_secs(25));
    let attempts = io.attempts.borrow();
    assert_eq!(attempts.len(), 4);
    for ((timeout, sent), remaining) in attempts.iter().zip([30, 25, 15, 5]) {
        assert_eq!(*timeout, Duration::from_secs(remaining));
        assert_eq!(sent, &body);
    }
    let module_io = ClockedRelay {
        now: std::cell::Cell::new(started),
        attempts: Default::default(),
        sleeps: Default::default(),
        module_gate_after_first: true,
    };
    let module_timing = Exchange {
        io: &module_io,
        ..timing
    };
    let outcome = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap()
        .block_on(exchange(
            &module_timing,
            &paths,
            &binding,
            &manifest,
            &body,
            [Duration::from_secs(5), Duration::from_secs(10)],
        ));
    let RouteOutcome::OutcomeUndetermined(text) = outcome else {
        panic!("expected final module refusal");
    };
    assert_eq!(text, "Plexus refused the bot write: request_deadline_exceeded. The request deadline expired before dispatch. GitHub received a request. Already-sent write steps: comment. Check GitHub before rerunning; a rerun may repeat the steps that were sent.");
    let attempts = module_io.attempts.borrow();
    assert_eq!(
        attempts.len(),
        2,
        "a not_sent deadline refusal is not retried"
    );
    assert!(attempts.iter().all(|(_, sent)| sent == &body));
}

/// A retried attempt only gets what is left of the relay budget, so a silent
/// reply to it is reported as an unknown outcome (87) at the budget, not a
/// fresh full budget after the retry sleep.
///
/// Whether the retry fits in the budget is decided on the exchange's clock,
/// so the exchange runs on a [`TestExchangeClock`] against the real consumer:
/// the first, answered attempt takes no time on it, the retry sleep takes its
/// 2000 ms and the silent retry the time the consumer really waited for it.
/// The first reply is held for 1100 ms, as a loaded runner can delay it. On
/// the real clock that leaves no room for the sleep inside the 3000 ms
/// budget, and the exchange rightly ends with plexus's named refusal (86)
/// instead. The numbers leave the first attempt 1900 ms before its own
/// timeout and the exchange 1000 ms of real time between its start and its
/// first clock reading.
#[test]
fn a_silent_retry_is_an_unknown_outcome_at_the_relay_budget() {
    let live = crate::gh_shim_ticket::ScopedTicket::issue("ses-budget-silent", "call-bs", "/p");
    let attempts = Arc::new(Mutex::new(0_usize));
    let handler_attempts = Arc::clone(&attempts);
    let handler: Handler = Arc::new(move |body: &Value| {
        if body["op"] == BINDINGS_READ_OPERATION {
            return bindings_ok();
        }
        let mut attempts = handler_attempts.lock().unwrap();
        *attempts += 1;
        if *attempts == 1 {
            std::thread::sleep(Duration::from_millis(1_100));
            plexus_refused("nonce_in_flight")
        } else {
            Value::Null
        }
    });
    let harness = harness(handler);
    let budget = Duration::from_millis(3_000);
    ATTEMPT_DEADLINES.with(|slot| *slot.borrow_mut() = Some(Vec::new()));
    USE_TEST_EXCHANGE_CLOCK.with(|clock| clock.set(true));
    let (status, _elapsed) = dispatch_timed(
        &harness,
        live.value(),
        [Duration::from_millis(2_000); 2],
        budget,
    );
    USE_TEST_EXCHANGE_CLOCK.with(|clock| clock.set(false));
    assert_eq!(status, OUTCOME_UNKNOWN_EXIT_STATUS);
    // Setup and scheduling do not consume the exchange budget. Observe the
    // actual CallOptions passed to the consumer: resetting the timeout for the
    // retry would give it a different deadline even if this thread ran late.
    let deadlines = ATTEMPT_DEADLINES.with(|slot| slot.borrow_mut().take().unwrap());
    assert_eq!(deadlines.len(), 2);
    assert_eq!(deadlines[0], deadlines[1], "retry received a fresh budget");
    assert_eq!(
        nonces(&harness).len(),
        2,
        "the silent retry is never resent"
    );
    let probe = super::super::read_last_probe(&harness.paths).expect("last probe");
    assert_eq!(probe.elapsed_ms, 3_000);
}

fn v16_manifest() -> Manifest {
    serde_json::from_str(include_str!("../fixtures/gh_shim/v16-manifest.json")).unwrap()
}

/// Run a governed `gh pr create` through dispatch against the v16 fixture and
/// report the exit status and whether upstream `gh` was reached.
fn dispatch_pr_create(harness: &Harness, ticket: Option<&str>) -> (i32, bool) {
    let manifest = v16_manifest();
    let args: Vec<OsString> = [
        "pr",
        "create",
        "-R",
        "cortexkit/aft",
        "--base",
        "main",
        "--head",
        "no-such-branch",
        "--title",
        "T",
        "--body",
        "B",
    ]
    .iter()
    .map(OsString::from)
    .collect();
    let classification = classify(&args, &manifest, "macos");
    assert!(matches!(classification, Classification::Governed { .. }));
    let rung = RungDetermination::r3(
        TEST_NOW,
        manifest.manifest_version,
        &RungRecordProvenance {
            image_path: "/opt/cortexkit/aft-gh-shim".to_string(),
            version: "test".to_string(),
            repo_key: "cortexkit/aft".to_string(),
        },
    )
    .record;
    let binding = AgentBinding {
        repo: "cortexkit/aft".to_string(),
        agent_id: "alfonso-aft".to_string(),
    };
    let mut upstream_reached = false;
    let status = dispatch_r3_with_relay_at(
        &args,
        classification,
        &manifest,
        &harness.paths,
        &rung,
        &binding,
        TEST_NOW,
        |_| {
            upstream_reached = true;
            0
        },
        &RelayContext {
            worker_broker: None,
            connection_file: Some(harness.connection_file.clone()),
            ticket: ticket.map(str::to_string),
            transient_delays: [Duration::from_millis(1), Duration::from_millis(1)],
            relay_budget: Duration::from_secs(5),
        },
        &harness._temp.path().join("storage"),
    );
    (status, upstream_reached)
}

/// Plexus's reply for a created pull request is `{number, url, state, draft}`.
/// `gh pr create` prints the URL, and the shim does the same.
#[test]
fn a_created_pull_request_prints_its_url() {
    let result = json!({
        "number": 7,
        "url": "https://github.com/cortexkit/aft/pull/7",
        "state": "open",
        "draft": false,
    });
    assert_eq!(
        rendered(completed(Some(result))),
        "https://github.com/cortexkit/aft/pull/7\n"
    );
    let live = crate::gh_shim_ticket::ScopedTicket::issue("ses-pr-create", "call-pc", "/p");
    let harness = harness(ticket_gated(vec![json!({
        "op": BOT_REQUEST_OPERATION, "status": "ok", "data": {
            "repo_binding_generation": 1,
            "result": {"status": "completed", "result": {
                "number": 7, "url": "https://github.com/cortexkit/aft/pull/7", "state": "open", "draft": false,
            }},
        },
    })]));
    let (status, upstream) = dispatch_pr_create(&harness, live.value());
    assert_eq!(status, 0);
    assert!(!upstream);
    let sent = harness.daemon.bot_requests();
    assert_eq!(sent.len(), 1);
    let request = &sent[0]["params"]["request"];
    assert_eq!(request["action"], "pr create");
    assert_eq!(request["target"], json!({}));
    assert_eq!(
        request["body"],
        json!({"title": "T", "body": "B", "base": "main", "head": "no-such-branch", "draft": false})
    );
    assert_eq!(request["repository"], "cortexkit/aft");
}

/// The shim cannot know which branches exist, so a head GitHub does not have
/// is GitHub's refusal to report. It comes back as a named seam refusal with
/// plexus's code verbatim, including GitHub's status and message, and is
/// neither retried nor handed to upstream `gh`.
#[test]
fn a_github_head_refusal_is_relayed_verbatim_and_never_retried() {
    let live = crate::gh_shim_ticket::ScopedTicket::issue("ses-pr-head", "call-ph", "/p");
    // GitHub answers an unknown head with 422 "Validation Failed" and an
    // error naming the `head` field as invalid. Plexus spells a vendor
    // refusal as `vendor_rejected{...}`; both the status-only spelling it
    // uses today and one carrying GitHub's message must pass through intact.
    for code in [
        "vendor_rejected{status: 422}",
        r#"vendor_rejected{status: 422, message: "Validation Failed", errors: [{"resource": "PullRequest", "field": "head", "code": "invalid"}]}"#,
    ] {
        let harness = harness(ticket_gated(vec![plexus_refused(code)]));
        let (status, upstream) = dispatch_pr_create(&harness, live.value());
        assert_eq!(status, REFUSAL_EXIT_STATUS, "{code}");
        assert!(!upstream, "{code} fell through to upstream gh");
        assert_eq!(nonces(&harness).len(), 1, "{code} was retried");
        let seam = super::super::seam_state(&harness.paths);
        assert_eq!(seam.last_seam_refusal.unwrap().code, code);
        // Keep GitHub's full code alongside the explanation.
        let text = plexus_refusal_text(code, &RefusalFacts::default());
        assert_eq!(text, format!("Plexus refused the bot write: {code}. GitHub rejected the request. GitHub received a request. The agent must change the request. Check GitHub before rerunning; a rerun may repeat the steps that were sent."));
        assert_eq!(RefusalCode::SeamRefusal.as_str(), "gh_shim_seam_refusal");
    }
    // Plexus's own `pr_head_cross_repository` refusal takes the same path.
    let harness = harness(ticket_gated(vec![plexus_refused(
        "pr_head_cross_repository",
    )]));
    let (status, upstream) = dispatch_pr_create(&harness, live.value());
    assert_eq!(status, REFUSAL_EXIT_STATUS);
    assert!(!upstream);
    assert_eq!(nonces(&harness).len(), 1);
    assert_eq!(
        super::super::seam_state(&harness.paths)
            .last_seam_refusal
            .unwrap()
            .code,
        "pr_head_cross_repository"
    );
}

#[test]
fn a_late_known_refusal_declines_retry_before_dispatch_with_the_approved_not_run_line() {
    struct LateRefusal {
        now: std::cell::Cell<Instant>,
        sent: std::cell::RefCell<Vec<Value>>,
    }
    impl ExchangeIo for LateRefusal {
        fn now(&self) -> Instant {
            self.now.get()
        }
        async fn sleep(&self, delay: Duration) {
            self.now.set(self.now() + delay);
        }
        async fn request(&self, bytes: Vec<u8>, _: CallOptions) -> Result<Vec<u8>, CallError> {
            let body: Value = serde_json::from_slice(&bytes).unwrap();
            if body["op"] == BINDINGS_READ_OPERATION {
                return Ok(serde_json::to_vec(&bindings_ok()).unwrap());
            }
            self.sent.borrow_mut().push(body);
            self.now.set(self.now() + Duration::from_secs(40));
            Ok(serde_json::to_vec(&plexus_refused("store_failure")).unwrap())
        }
    }
    let started = Instant::now();
    let io = LateRefusal {
        now: std::cell::Cell::new(started),
        sent: Default::default(),
    };
    let temp = tempfile::tempdir().unwrap();
    let paths = StatePaths::from_root(temp.path().join("state"));
    let manifest = v12_manifest();
    let binding = AgentBinding {
        repo: "cortexkit/aft".into(),
        agent_id: "alfonso-aft".into(),
    };
    let stage = Mutex::new(ProbeStage::Request);
    let timing = Exchange {
        io: &io,
        ticket: "test-ticket",
        stage: &stage,
        started,
        budget: RELAY_BUDGET,
    };
    let body = json!({"op":BOT_REQUEST_OPERATION,"params":{"request_nonce":"same-nonce"}});
    let outcome = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap()
        .block_on(exchange(
            &timing,
            &paths,
            &binding,
            &manifest,
            &body,
            TRANSIENT_RETRY_DELAYS,
        ));
    let RouteOutcome::GovernanceUnavailableTimedOut { stage, elapsed_ms } = outcome else {
        panic!("expected a proven not-sent timeout, not outcome_unknown: {outcome:?}");
    };
    assert_eq!(stage, ProbeStage::Request);
    assert_eq!(elapsed_ms, 45_000);
    assert_eq!(
        io.sent.borrow().as_slice(),
        &[body],
        "only the known-refused attempt reached the wire"
    );
    assert_eq!(super::super::governance_probe_timeout_text(elapsed_ms, stage),
        "governance probe timed out after 45000 ms at request (daemon may be busy; host load?) - this repository's actions are identity-governed, so the command was not run; retry");
}

#[test]
fn a_live_binding_read_must_name_only_this_agent_once_with_a_handle() {
    let row = |repository: &str, agent: &str, handle: &str| json!({"repository":repository,"agent_id":agent,"app_handle_id":handle});
    let check = |rows: Vec<Value>| {
        check_live_bindings(
            "agent-x",
            &json!({"result":{"repo_binding_generation":6,"bindings":rows}}),
        )
        .map_err(|outcome| match outcome {
            RouteOutcome::RelayRefusal { code, text } => (code, text),
            other => panic!("unexpected outcome {other:?}"),
        })
    };
    assert_eq!(check(vec![row("o/x", "agent-x", "h")]), Ok(6));
    assert_eq!(check(vec![]), Ok(6));
    let (code, text) = check(vec![row("o/a", "agent-y", "h")]).unwrap_err();
    assert_eq!(code, "agent_identity_conflict");
    assert!(
        text.contains("The repository is bound to another agent's bot."),
        "{text}"
    );
    let (code, text) =
        check(vec![row("o/x", "agent-x", "h"), row("O/X", "agent-x", "h")]).unwrap_err();
    assert_eq!(code, "binding_view_mismatch");
    assert_eq!(
        text,
        "plexus's bindings read named O/X twice; governed writes stay refused until Service Connections lists it once"
    );
    assert_eq!(
        check(vec![row("o/x", "agent-x", "")]).unwrap_err().0,
        "binding_view_mismatch"
    );
}
