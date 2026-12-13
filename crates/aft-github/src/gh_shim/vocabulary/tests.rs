use super::*;
use crate::gh_shim::plexus_contract_judge::{load_vectors, ContractExpect, REQUEST_KINDS};
use serde_json::json;
use std::collections::BTreeSet;

#[test]
fn pinned_vocabulary_matches_all_definition_digests() {
    assert_eq!(
        format!("{:x}", Sha256::digest(BYTES)),
        "62298a8cb76c88b4e332020c4ca2e1ec889ebbb59b95d67d133852f6e7277362"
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
fn every_shim_read_action_is_a_vendored_read_singleton() {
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
        assert_eq!(vocabulary.actions[id].definition, [id]);
        assert_eq!(
            read_request_digest(&serialized),
            Ok(Some(vocabulary.actions[id].definition_digest.as_str()))
        );
    }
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
