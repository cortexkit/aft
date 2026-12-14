use std::sync::Arc;

use serde_json::{json, Value};
use subc_protocol::{Frame, FrameType, Principal};
use tokio::sync::mpsc;

use crate::subc::{
    admit_management_flow_request, control_flags, handle_metadata_route_request, test_support,
    DispatchPathMetrics, ManagementAdmission, ManagementIdentity,
};

pub(super) fn record() -> Vec<(&'static str, Vec<u8>)> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async {
        let storage = tempfile::tempdir().unwrap();
        let app = test_support::test_ctx().app();
        let identity = ManagementIdentity {
            admission: ManagementAdmission::Occipital,
            principal: Some(Principal::Reserved {
                module_id: "occipital".into(),
            }),
            ..Default::default()
        };
        let metrics = Arc::new(DispatchPathMetrics::new());
        let mut replies = Vec::new();
        // Chat Views omits the preset. Keep that read as well as each explicit
        // preset so consumers can replay the reply for either request shape.
        for (name, arguments) in [
            ("default", json!({})),
            ("head", json!({"preset":"head"})),
            ("worker", json!({"preset":"worker"})),
            ("reader", json!({"preset":"reader"})),
        ] {
            let body = json!({"name":"tool.catalog","arguments":arguments});
            admit_management_flow_request(&identity, Some(&body)).unwrap();
            let frame = Frame::build(
                FrameType::Request,
                control_flags(),
                41,
                1,
                1,
                serde_json::to_vec(&body).unwrap(),
            )
            .unwrap();
            let (tx, mut rx) = mpsc::channel(1);
            handle_metadata_route_request(&tx, &frame, &metrics, &identity, &app, storage.path())
                .await
                .unwrap();
            let reply = rx.try_recv().expect("catalog handler sent a reply");
            let answer: Value = serde_json::from_slice(&reply.body).unwrap();
            assert_eq!(reply.header.ty, FrameType::Response, "{name}: {answer}");
            assert_eq!(reply.header.corr, frame.header.corr, "{name}");
            assert!(
                answer["tools"]
                    .as_array()
                    .is_some_and(|tools| !tools.is_empty()),
                "{name}: expected a full catalog"
            );
            assert!(
                answer["generation"]
                    .as_str()
                    .is_some_and(|generation| !generation.is_empty()),
                "{name}: no catalog generation"
            );
            assert_eq!(answer["generation"], answer["catalog_digest"], "{name}");
            replies.push((name, reply.body.to_vec()));
        }
        replies
    })
}
