use cortexkit_project_identity::EnumerateReply;
use serde_json::{json, Value};
use std::path::Path;

pub fn stamp(claim: Value) -> Value {
    json!({
        "owner": {"kind":"reserved", "module_id":"callosum"},
        "ref":"remote-session", "kind":"federated", "scope_epoch":1,
        "workdir":"relative-on-A", "owner_authorized":false,
        "attributes": {
            "agent_id":"not-the-remote-caller",
            "federated": {
                "peer_class":"computer", "peer_fingerprint":"a".repeat(32),
                "peer_box_id":"b".repeat(32), "peer_name":"Computer A", "pairing_id":"pairing-A",
                "origin_principal":{"kind":"reserved", "module_id":"llm-runner"},
                "project":{"project_id":"B-project", "root_key":{"kind":"label", "key":"B-root"}},
                "remote_claim":claim,
            }
        }
    })
}

pub fn registry(root: &Path) -> EnumerateReply {
    serde_json::from_value(json!({
        "workspaces": [], "generation": 1, "incarnation": "local-registry",
        "projects": [{
            "projectId": "B-project", "name": "B's project", "roots": [root],
            "implicit": false, "refKind": "local",
            "rootRecords": [{
                "root": root, "remotes": [], "rootKey": {"kind":"label", "rootKey":"B-root"},
                "identity":"unbound", "approval":{"state":"unapproved"}
            }]
        }]
    }))
    .unwrap()
}
