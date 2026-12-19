//! Management admission and display-read dispatch tests.

use super::*;

#[test]
fn display_read_only_admission_preserves_other_management_and_occipital_limits() {
    let display = ManagementIdentity {
        principal: Some(Principal::Reserved {
            module_id: "third-party-display".into(),
        }),
        admission: ManagementAdmission::DisplayOnly,
        ..Default::default()
    };
    assert_eq!(
        trust_for_principal(&display.principal),
        BindTrust::Untrusted
    );
    let manifest = manifest::build_manifest();
    for role in manifest.provides {
        if let subc_protocol::manifest::ProviderRole::ManagementSurface { operations, .. } = role {
            for op in operations {
                let request = json!({"name":op.name,"arguments":{}});
                let admitted = admit_management_flow_request(&display, Some(&request)).is_ok();
                assert_eq!(
                    admitted,
                    op.name == cortexkit_role_tool_display::DISPLAY_READ,
                    "{}",
                    op.name
                );
            }
        }
    }
    let occipital = ManagementIdentity {
        admission: ManagementAdmission::Occipital,
        ..Default::default()
    };
    for name in [
        "role.describe",
        "tool.views",
        "tool.catalog",
        cortexkit_role_tool_display::DISPLAY_READ,
    ] {
        assert!(
            admit_management_flow_request(&occipital, Some(&json!({"name":name}))).is_ok(),
            "{name}"
        );
    }
    // Occipital's live display reads name the operation with `op`.
    assert!(admit_management_flow_request(
        &occipital,
        Some(&json!({"op":cortexkit_role_tool_display::DISPLAY_READ,"record_id":"r"}))
    )
    .is_ok());
    for name in ["health.digest", "late_results", "memory.census"] {
        assert!(admit_management_flow_request(&occipital, Some(&json!({"name":name}))).is_err());
    }
    for method in ["commands.describe", "commands.preview", "commands.run"] {
        let error =
            admit_management_flow_request(&occipital, Some(&json!({"method":method}))).unwrap_err();
        assert_eq!(error.code, "route_not_admitted", "{method}");
        assert_eq!(
            error.message,
            "Occipital's AFT management route serves only display reads and provider metadata"
        );
    }
}

#[tokio::test]
async fn display_read_dispatch_uses_final_denied_for_non_display_routes() {
    let metrics = Arc::new(DispatchPathMetrics::new());
    let (tx, mut rx) = mpsc::channel(4);
    let body = json!({"name":cortexkit_role_tool_display::DISPLAY_READ,"arguments":{"record_id":"record:1"}});
    let request = Frame::build(
        FrameType::Request,
        control_flags(),
        9,
        1,
        42,
        serde_json::to_vec(&body).unwrap(),
    )
    .unwrap();
    dispatch_display_read(&tx, &metrics, &request, None, &body);
    let response = tokio::time::timeout(Duration::from_secs(30), rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(response.header.ty, FrameType::Error);
    assert_eq!(response.header.corr, 42);
    assert_eq!(
        serde_json::from_slice::<Value>(&response.body).unwrap()["code"],
        cortexkit_role_tool_display::DISPLAY_READ_DENIED
    );
}
