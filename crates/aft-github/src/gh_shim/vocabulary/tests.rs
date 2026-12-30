use super::*;
use crate::gh_shim::plexus_contract_judge::{load_vectors, ContractExpect, REQUEST_KINDS};
use serde_json::json;
use std::collections::BTreeSet;

#[test]
fn pinned_vocabulary_matches_all_definition_digests() {
    assert_eq!(
        format!("{:x}", Sha256::digest(BYTES)),
        "8b7b859a7bbb685311eb6958373ea8d403d3b4fb94801b42051ad27cbe9d71ec"
    );
    assert!(
        !BYTES.ends_with(b"\n"),
        "canonical vocabulary has no trailing newline"
    );
    assert!(available());
    let mut broken: Value = serde_json::from_slice(BYTES).unwrap();
    broken["matcher_version"] = json!("github-rest-graphql/invalid");
    assert!(
        matches!(Vocabulary::load(&serde_json::to_vec(&broken).unwrap()), Err(error) if error.starts_with("definition digest differs"))
    );
}

#[test]
fn every_shim_write_uses_a_vendored_action_with_the_expected_effect() {
    let vocabulary = loaded().unwrap();
    let mut seen = BTreeSet::new();
    for vector in load_vectors()
        .into_iter()
        .filter(|v| v.expect == ContractExpect::Accepted)
    {
        let id = write_action::from_request(&vector.request)
            .unwrap_or_else(|| panic!("{} has no action", vector.name));
        let action = &vocabulary.actions[id];
        let expected = match id {
            "pr_dequeue" | "pr_draft" | "pr_enqueue" | "resolve_thread" | "unresolve_thread"
            | "stack_add" | "stack_create" | "stack_unstack" => Effect::Change,
            _ => Effect::Send,
        };
        assert_eq!(action.effect, expected, "{id}");
        assert_eq!(
            write_digest(&vector.request),
            Some(action.definition_digest.as_str())
        );
        seen.insert(id);
    }
    assert_eq!(seen, BTreeSet::from(REQUEST_KINDS));
}

#[test]
fn every_shim_read_uses_a_vendored_read_action() {
    use crate::gh_shim::read_contract::Request;
    let vocabulary = loaded().unwrap();
    for (id, args) in [
        (
            "github.repo.get",
            json!({"path":"", "accept":"application/vnd.github+json"}),
        ),
        ("github.search.code", json!({"q":"needle"})),
        ("github.search.issues", json!({"q":"needle"})),
        ("github.actions.job_log", json!({"job_id":42})),
    ] {
        let request: Request =
            serde_json::from_value(json!({"action":id,"args":args,"repository":"cortexkit/aft"}))
                .unwrap();
        let serialized = serde_json::to_value(request).unwrap();
        assert_eq!(serialized["action"], id);
        assert_eq!(vocabulary.actions[id].effect, Effect::Read);
        if id == "github.actions.job_log" {
            assert_eq!(
                vocabulary.actions[id].definition,
                ["github.actions.job.get", id]
            );
        } else {
            assert_eq!(vocabulary.actions[id].definition, [id]);
        }
        assert_eq!(
            read_request_digest(&serialized),
            Ok(Some(vocabulary.actions[id].definition_digest.as_str()))
        );
    }
}

#[test]
fn v1_1_actions_with_pre_reads_send_their_pinned_digests() {
    let vectors = load_vectors();
    for (id, expected) in [
        (
            "comment_edit",
            "b492833683507127022588b204ac39525a42cf9ec176106e09184fb212a15d92",
        ),
        (
            "comment_edit_last",
            "e4d051d1a3f50b151c643ad123114fe7d8f06a1c3681e538cbb5e5ecdc142bff",
        ),
        (
            "github.actions.job_log",
            "328aeab3a08d126b7e46ce23bda9a7af8972141bc2448801d07b17b9776be079",
        ),
        (
            "issue_edit",
            "13120f74b07ef4ece410bab67426b4323825e684d25b308dc019efff56f0894b",
        ),
        (
            "pr_dequeue",
            "4971fd0d2b599b0aa23a746ee172e63690a158a21530504e5687895d17ebe389",
        ),
        (
            "pr_draft",
            "3ae922a12e0bf1f000085e7014b93d9ba7ceb0e232ca113b02af4da9b875ddf9",
        ),
        (
            "pr_edit",
            "83b4634b788077a07d121c758440bceb3a8b34648c971b771d265e4fe71e0540",
        ),
        (
            "pr_enqueue",
            "0a8771354e6c0d861ad34b780864f9613f3d8f4e84cef3d4d034a9c8b507b994",
        ),
        (
            "pr_ready",
            "551a9096102c61169ef689005e578279be64bbfd2741dc7aa4f07983ebf25acb",
        ),
        (
            "resolve_thread",
            "953277e4a152e4e6c76d8ba44d60ca77a9092af84b9a6e8523c4d895c4327f22",
        ),
        (
            "stack_add",
            "af2a88b7fe5f31e0a3aef91d52e17a5844c1d72e7f4059975d4fe22c11418580",
        ),
        (
            "stack_create",
            "71dccd6c4783a006892e846f436739bde19e236a8715dfdbadd72e97c542e3bb",
        ),
        (
            "stack_unstack",
            "badaf10b5f82059557c5d35e1cd5d9d5da73cbd995f9c4e0bda94935b761fa42",
        ),
        (
            "unresolve_thread",
            "f4ec5c9f7a057463c952808934872e0fd5d6eb762a8853b0b1a797f52a0e033a",
        ),
    ] {
        if id == "github.actions.job_log" {
            let arguments = json!({"action":id,"repository":"cortexkit/aft","args":{"job_id":42}});
            assert_eq!(read_request_digest(&arguments), Ok(Some(expected)), "{id}");
        } else {
            let request = &vectors
                .iter()
                .find(|vector| {
                    vector.expect == ContractExpect::Accepted
                        && write_action::from_request(&vector.request) == Some(id)
                })
                .unwrap_or_else(|| panic!("no accepted vector for {id}"))
                .request;
            assert_eq!(write_digest(request), Some(expected), "{id}");
        }
    }
}

#[test]
fn repo_get_job_log_suffix_uses_the_action_named_for_the_matched_kind() {
    let vocabulary = loaded().unwrap();
    let args = json!({"action":"github.repo.get", "repository":"cortexkit/aft", "args":{"path":"actions/jobs/42/logs"}});
    assert_eq!(
        repo_get::selected_kind(&vocabulary.kinds, &args),
        Some("github.actions.job_log")
    );
    assert_eq!(
        read_request_digest(&args),
        Ok(Some(
            "328aeab3a08d126b7e46ce23bda9a7af8972141bc2448801d07b17b9776be079"
        ))
    );
}

#[test]
fn repo_get_rejects_multiple_matching_kinds() {
    let vocabulary = loaded().unwrap();
    let mut kinds = vocabulary.kinds.clone();
    let mut other = kinds
        .iter()
        .find(|kind| kind["kind"] == "github.issue.get")
        .unwrap()
        .clone();
    other["kind"] = json!("another.kind");
    kinds.push(other);
    let args = json!({"action":"github.repo.get", "repository":"cortexkit/aft", "args":{"path":"issues/42"}});
    assert_eq!(
        repo_get::selected_kind(&vocabulary.kinds, &args),
        Some("github.issue.get")
    );
    assert_eq!(repo_get::selected_kind(&kinds, &args), None);
}

/// Both comment deletion tuples map to the v1.6 write actions with `change`
/// effect and the pinned definition digests from the vocabulary file.
#[test]
fn comment_delete_actions_resolve_to_their_v1_6_digests() {
    let vocabulary = loaded().unwrap();
    for (tuple, id, digest) in [
        (
            "api:DELETE:/repos/*/*/issues/comments/*",
            "comment_delete",
            "ce584e262866b639bb02fdd50361907d795a9999f696825dc5417b657f2f057f",
        ),
        (
            "api:DELETE:/repos/*/*/pulls/comments/*",
            "review_comment_delete",
            "1ebeef18ca3587075fc90d4f043c0ae7aaeb342054e1350213f064126b48ac6c",
        ),
    ] {
        let request = json!({
            "operation": "gh.route",
            "gh_route_schema": 1,
            "action": tuple,
            "repository": "org/repo",
            "target": {"comment_id": "123"},
        });
        assert_eq!(write_action::from_request(&request), Some(id), "{tuple}");
        let action = &vocabulary.actions[id];
        assert_eq!(action.effect, Effect::Change, "{id}");
        assert_eq!(action.definition_digest, digest, "{id}");
        assert_eq!(
            write_digest(&request),
            Some(digest),
            "write_digest resolves {id}"
        );
    }
}

#[test]
fn issue_label_action_resolves_to_its_v1_7_digest() {
    let action = &loaded().unwrap().actions["issue_label"];
    assert_eq!(action.effect, Effect::Change);
    assert_eq!(
        action.definition,
        [
            "add_labels_to_issue",
            "github.issue.get",
            "github.label.list",
            "remove_labels_from_issue",
        ]
    );
    assert_eq!(
        action.definition_digest,
        "5e547a4b98d2e9f9d111282d3af2926ceac86bc441aca37673ba103ed49edfb3"
    );
}
