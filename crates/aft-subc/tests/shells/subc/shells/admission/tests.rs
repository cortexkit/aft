use super::*;
use subc_protocol::{
    peer::OperatorApp,
    scope::{ScopeKind, ScopeStamp},
};

fn desktop() -> ManagementIdentity {
    ManagementIdentity {
        principal: Some(Principal::Direct),
        operator_app: Some(OperatorApp::new("alfonso-desktop", 42)),
        ..Default::default()
    }
}

#[test]
fn shells_v1_federated_operator_gate_checks_principal_and_harness() {
    let callosum = Principal::Reserved {
        module_id: "callosum".into(),
    };
    for (principal, harness, expected) in [
        (Some(&callosum), Some("fed-phone:person"), true),
        (Some(&callosum), Some("fed-sim:person"), true),
        (Some(&callosum), Some("fed-app:person"), true),
        (Some(&callosum), Some("fed-computer:person"), false),
        (Some(&callosum), Some("fed-unknown:person"), false),
        (Some(&callosum), Some("fed-application:person"), false),
        (Some(&callosum), Some("callosum-self"), false),
        (Some(&callosum), None, false),
        (None, Some("fed-phone:person"), false),
    ] {
        assert_eq!(federated_operator(principal, harness, false), expected);
        assert!(!federated_operator(principal, harness, true));
        let mut identity = ManagementIdentity {
            principal: principal.cloned(),
            harness: harness.map(str::to_owned),
            ..Default::default()
        };
        for method in OPERATIONS {
            let request = serde_json::json!({"method":method, "params":{"task_id":"bg_1"}});
            if !expected {
                assert_eq!(
                    admit(&identity, &request).err().unwrap().code,
                    "shells_operator_required"
                );
            }
        }
        identity.scope = Some(ScopeStamp::new(
            callosum.clone(),
            "test",
            1,
            ScopeKind::Head,
        ));
        assert_eq!(
            admit_operator(&identity, "shells.list").unwrap_err().code,
            "shells_operator_required"
        );
    }
    for principal in [
        Principal::Direct,
        Principal::Unverified,
        Principal::Reserved {
            module_id: "prefrontal-core".into(),
        },
        Principal::Reserved {
            module_id: "cingulate".into(),
        },
    ] {
        assert!(!federated_operator(
            Some(&principal),
            Some("fed-phone:person"),
            false
        ));
    }
}

#[test]
fn shells_v1_direct_operator_requires_the_desktop_stamp_on_an_unscoped_local_route() {
    assert!(admit_operator(&desktop(), "shells.list").is_ok());
    for identity in [
        ManagementIdentity {
            operator_app: None,
            ..desktop()
        },
        ManagementIdentity {
            operator_app: Some(OperatorApp::new("other-app", 42)),
            ..desktop()
        },
        ManagementIdentity {
            harness: Some("fed:facade".into()),
            ..desktop()
        },
        ManagementIdentity {
            scope: Some(ScopeStamp::new(
                Principal::Direct,
                "test",
                1,
                ScopeKind::Head,
            )),
            ..desktop()
        },
    ] {
        assert_eq!(
            admit_operator(&identity, "shells.list").unwrap_err().code,
            "operator_carrier_required"
        );
    }
}

#[test]
fn shells_v1_rejects_malformed_parameters_before_registry_access() {
    for (method, params) in [
        ("shells.list", serde_json::json!({"agent_ids":7})),
        ("shells.watch", serde_json::json!({"status":"yes"})),
        ("shells.output", serde_json::json!({})),
        (
            "shells.output",
            serde_json::json!({"task_id":"bg_1","ansi":"base64"}),
        ),
        (
            "shells.output",
            serde_json::json!({"task_id":"bg_1","max_chunk_bytes":65537}),
        ),
        (
            "shells.output",
            serde_json::json!({"task_id":"bg_1","max_chunk_bytes":63}),
        ),
        ("aft.status", serde_json::json!({"agent_ids":[7]})),
    ] {
        assert_eq!(
            admit(
                &desktop(),
                &serde_json::json!({"method":method,"params":params})
            )
            .err()
            .unwrap()
            .code,
            "invalid_params"
        );
    }
}
