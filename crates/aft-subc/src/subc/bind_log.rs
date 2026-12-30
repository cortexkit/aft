use super::{BindTrust, Principal, RouteChannel};
use std::path::Path;

pub(super) struct OpenedRoute {
    harness: String,
    session: String,
    principal: String,
    trust: BindTrust,
    scope: String,
    role_versions: &'static str,
    consumer_capabilities: String,
    consumer_capabilities_total: usize,
    tool_result_v1: bool,
    held_reply_v1: bool,
    elicitation: bool,
}

impl OpenedRoute {
    pub(super) fn new(
        identity: &subc_protocol::BindIdentity,
        principal: &Option<Principal>,
        trust: BindTrust,
        scope: Option<&subc_protocol::scope::ScopeStamp>,
        has_role_versions: bool,
        capabilities: &[String],
    ) -> Self {
        let has = |name| capabilities.iter().any(|capability| capability == name);
        let tool_result_v1 = has(super::result_body::RESULT_FORMAT);
        let held_reply_v1 = has("held-reply/v1");
        let consumer_capabilities = if capabilities.len() == 2 && tool_result_v1 && held_reply_v1 {
            "usual".into()
        } else {
            format!("{:?}", &capabilities[..capabilities.len().min(8)])
        };
        Self {
            harness: identity.harness.clone(),
            session: identity.session.clone(),
            principal: super::principal_label(principal),
            trust,
            scope: scope.map_or_else(
                || "none".into(),
                |stamp| format!("{:?}", stamp.kind).to_lowercase(),
            ),
            role_versions: if has_role_versions {
                "declared"
            } else {
                "none"
            },
            consumer_capabilities,
            consumer_capabilities_total: capabilities.len(),
            tool_result_v1,
            held_reply_v1,
            elicitation: has("elicitation"),
        }
    }

    pub(super) fn record(&self, route: RouteChannel, root: Option<&Path>, management: bool) {
        let route_kind = if management { "management" } else { "tool" };
        let root = root.map_or_else(|| "none".into(), |path| path.display().to_string());
        if management && self.harness == "aft-gh-shim" && self.session.starts_with("gh-shim:") {
            tracing::debug!(
                %route, module = "aft", route_kind, path = %root,
                harness = %self.harness, session = %self.session, principal = %self.principal,
                trust = self.trust.label(), scope = %self.scope, role_versions = self.role_versions,
                consumer_capabilities = %self.consumer_capabilities,
                consumer_capabilities_total = self.consumer_capabilities_total,
                tool_result_v1 = self.tool_result_v1, held_reply_v1 = self.held_reply_v1,
                elicitation = self.elicitation,
                "subc opened a GitHub shim route"
            );
        } else {
            tracing::info!(
                %route, module = "aft", route_kind, path = %root,
                harness = %self.harness, session = %self.session, principal = %self.principal,
                trust = self.trust.label(), scope = %self.scope, role_versions = self.role_versions,
                consumer_capabilities = %self.consumer_capabilities,
                consumer_capabilities_total = self.consumer_capabilities_total,
                tool_result_v1 = self.tool_result_v1, held_reply_v1 = self.held_reply_v1,
                elicitation = self.elicitation,
                "subc opened a route"
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::*;

    fn bind_answer(
        principal: &Option<Principal>,
        harness: &str,
        capabilities: &[String],
    ) -> (Frame, Option<ManagementIdentity>) {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            let app = crate::test_app();
            let executor = Arc::new(Executor::new());
            let (writer, mut replies) = mpsc::channel(8);
            let (completion, mut completed) = mpsc::channel(8);
            let (lossy_tx, _lossy_rx) = mpsc::channel(8);
            let (reliable_tx, _reliable_rx) = push::ReliableIngress::channel(Arc::default());
            let a0 = A0Egress::new(writer.clone(), completion.clone());
            let mut epochs = HashMap::new();
            let metrics = Arc::new(DispatchPathMetrics::new());
            let senders = PushSenders {
                lossy_tx,
                reliable_tx,
                lossy_overflow: Arc::new(push::LossyOverflow::default()),
                lossy_seq: Arc::new(AtomicU64::new(0)),
            };
            let request = {
                let mut bind = serde_json::to_value(ModuleControlRequest::RouteBind {
                    route_channel: 7,
                    epoch: 1,
                    target: RouteTarget::ManagementSurface {
                        module_id: "aft".into(),
                    },
                    identity: subc_protocol::BindIdentity::new(
                        harness,
                        if harness == "aft-gh-shim" {
                            "gh-shim:bind-log"
                        } else {
                            "bind-log"
                        },
                    ),
                    principal: principal.clone(),
                    consumer_capabilities: if capabilities.is_empty() {
                        None
                    } else {
                        Some(capabilities.to_vec())
                    },
                    admission_facts: Default::default(),
                    scope: None,
                    role_versions: None,
                    call_mode: None,
                })
                .unwrap();
                bind["identity"]["project_root"] = serde_json::json!(Path::new("."));

                bind
            };
            let frame = Frame::build(
                FrameType::Request,
                control_flags(),
                0,
                0,
                91,
                serde_json::to_vec(&request).unwrap(),
            )
            .unwrap();
            handle_control_request(
                &writer,
                &writer,
                &a0,
                None,
                &frame,
                &app,
                &executor,
                &Arc::new(standing::StandingActor::new(app.clone(), executor.clone())),
                &mut HashMap::new(),
                &mut HashMap::new(),
                &mut epochs,
                &mut HashMap::new(),
                &mut HashMap::new(),
                &mut RootChannels::default(),
                &mut HashMap::new(),
                &mut HashMap::new(),
                &mut HashMap::new(),
                &mut HashMap::new(),
                &mut HashMap::new(),
                &Arc::new(StdMutex::new(HashMap::new())),
                &mut PendingSubcResponses::default(),
                &mut RetryBuffer::new(),
                &mut PushBuffer::default(),
                &mut SessionIdentities::default(),
                &Arc::new(Notify::new()),
                &completion,
                &metrics,
                None,
                &HealthRollupCache::new(),
                &senders,
                |_, _| panic!("management bind must not dispatch a tool"),
                None,
                None,
                usize::MAX,
                None,
                // A management bind creates no actor, so no storage is opened.
                Path::new("unused-management-storage"),
            )
            .await
            .unwrap();
            let mut reply = replies.try_recv().expect("management bind answer");
            assert_eq!(reply.header.corr, 91);
            let identity = if reply.header.ty == FrameType::Response {
                assert!(reply.begin_ack_write());
                reply.finish_ack_write(true);
                let mut management = HashMap::new();
                installed_routes::process_route_bind_completion(
                    &writer,
                    completed.recv().await.expect("written management ack"),
                    &a0,
                    |_| {},
                    &mut management,
                    &mut HashMap::new(),
                    &mut RootChannels::default(),
                    &mut SessionIdentities::default(),
                    &mut PushBuffer::default(),
                    &mut HashMap::new(),
                    &mut HashMap::new(),
                    &mut epochs,
                    &executor,
                    &Arc::new(Notify::new()),
                    &metrics,
                    None,
                    &app.route_delivery_sessions,
                )
                .await
                .unwrap();
                Some(
                    management
                        .remove(&route_key(7, 1))
                        .expect("installed management route"),
                )
            } else {
                None
            };
            (reply.frame.clone(), identity)
        })
    }

    fn bind(principal: &Option<Principal>, harness: &str, capabilities: &[String]) {
        let (reply, _) = bind_answer(principal, harness, capabilities);
        if matches!(
            principal,
            Some(Principal::Direct | Principal::Reserved { .. })
        ) {
            let decoded: ModuleControlResponse = serde_json::from_slice(&reply.body).unwrap();
            assert!(matches!(
                decoded,
                ModuleControlResponse::RouteBindAck { .. }
            ));
        } else {
            assert_eq!(reply.header.ty, FrameType::Error);
        }
    }

    #[test]
    fn management_bind_for_displays_requires_the_catalog_display_declaration() {
        let entry = |id: &str, provides: Vec<&str>| -> subc_client_rs::CatalogEntry {
            serde_json::from_value(json!({
                "module_id": id, "roles": [], "control_ops": [],
                "capabilities": {"provides": provides, "requires": [], "must_never_reach": []}
            }))
            .unwrap()
        };
        let other = Some(Principal::Reserved {
            module_id: "other-module".into(),
        });
        let display = Some(Principal::Reserved {
            module_id: "display-module".into(),
        });
        for modules in [
            vec![entry("other-module", vec![])],
            vec![
                entry("other-module", vec![]),
                entry("display-module", vec!["tool-display/v1"]),
            ],
        ] {
            let reader = rich_ui::display::declared_display(&modules);
            aft_engine::test_bridge::display_data::with_test_reader(reader.as_deref(), || {
                let (reply, route) = bind_answer(&other, "other-module", &[]);
                assert_eq!(reply.header.ty, FrameType::Response);
                let route = route.expect("a local module gets a route for shell.scan");
                assert!(route.admission == ManagementAdmission::ShellScanOnly);

                let (reply, route) = bind_answer(&display, "display-module", &[]);
                if reader.is_none() {
                    assert_eq!(reply.header.ty, FrameType::Response);
                    let route = route.expect("a local module gets a route for shell.scan");
                    assert!(route.admission == ManagementAdmission::ShellScanOnly);
                    return;
                }
                assert_eq!(reply.header.ty, FrameType::Response);
                assert!(matches!(
                    serde_json::from_slice::<ModuleControlResponse>(&reply.body).unwrap(),
                    ModuleControlResponse::RouteBindAck { .. }
                ));
                let route = route.expect("declaring display module has an installed route");
                assert!(route.admission == ManagementAdmission::DisplayOnly);
                for role in manifest::build_manifest().provides {
                    if let subc_protocol::manifest::ProviderRole::ManagementSurface {
                        operations,
                        ..
                    } = role
                    {
                        for op in operations {
                            for request in [json!({"name": op.name}), json!({"op": op.name})] {
                                assert_eq!(
                                    admit_management_flow_request(&route, Some(&request)).is_ok(),
                                    op.name == cortexkit_role_tool_display::DISPLAY_READ,
                                    "{}",
                                    op.name
                                );
                            }
                        }
                    }
                }
            });
        }
        let flow = ManagementIdentity {
            admission: ManagementAdmission::FlowOnly,
            ..Default::default()
        };
        assert_eq!(
            admit_management_flow_request(&flow, Some(&json!({"op": "display.read"})))
                .unwrap_err()
                .code,
            "flow_scope_not_supported"
        );
    }

    #[test]
    fn a_module_route_serves_shell_scan_and_no_other_management_operation() {
        let module = Some(Principal::Reserved {
            module_id: "house-rules".into(),
        });
        let (_, route) = bind_answer(&module, "house-rules", &[]);
        let route = route.expect("a local module gets a route for shell.scan");
        assert!(route.admission == ManagementAdmission::ShellScanOnly);
        assert_eq!(route.folder.as_deref(), Some(Path::new(".")));
        let mut operations = 0;
        for role in manifest::build_manifest().provides {
            let subc_protocol::manifest::ProviderRole::ManagementSurface {
                operations: declared,
                ..
            } = role
            else {
                continue;
            };
            for op in declared {
                operations += 1;
                for key in ["op", "name", "method"] {
                    let admitted =
                        admit_management_flow_request(&route, Some(&json!({ key: op.name })));
                    assert_eq!(
                        admitted.is_ok(),
                        key == "op" && op.name == shell_scan::OPERATION,
                        "{key}: {}",
                        op.name
                    );
                    if let Err(error) = admitted {
                        assert_eq!(error.code, "route_not_admitted", "{key}: {}", op.name);
                    }
                }
                // A second name in the same request opens nothing either.
                if op.name != shell_scan::OPERATION {
                    let both = json!({"op": shell_scan::OPERATION, "name": op.name});
                    assert!(admit_management_flow_request(&route, Some(&both)).is_err());
                }
            }
        }
        assert!(operations > 20, "the manifest lists AFT's operations");
        assert!(admit_management_flow_request(&route, None).is_err());
        assert!(admit_management_flow_request(&route, Some(&json!({"op": "tool.call"}))).is_err());
    }

    #[test]
    fn remote_mcp_and_unproven_callers_get_no_shell_scan_route() {
        let module = Some(Principal::Reserved {
            module_id: "house-rules".into(),
        });
        for (principal, harness) in [
            (&module, "fed:phone"),
            (&module, "mcp:some-client"),
            (&Some(Principal::Unverified), "house-rules"),
            (&None, "house-rules"),
            (&Some(Principal::Direct), "fed:phone"),
        ] {
            let (reply, route) = bind_answer(principal, harness, &[]);
            assert_eq!(reply.header.ty, FrameType::Error, "{principal:?} {harness}");
            let error: ErrorBody = serde_json::from_slice(&reply.body).unwrap();
            assert_eq!(error.code, "route_refused", "{principal:?} {harness}");
            assert!(route.is_none());
        }
    }

    #[test]
    fn bind_log_has_one_info_per_open_route_and_debug_for_gh_shim() {
        let principal = Some(Principal::Reserved {
            module_id: "opencode".to_string(),
        });
        let (_, lines) = crate::logging::capture_log_lines(|| {
            bind(
                &principal,
                "opencode",
                &["tool-result/v1".into(), "held-reply/v1".into()],
            );
            bind(&None, "mcp", &[]);
            bind(
                &Some(Principal::Reserved {
                    module_id: "thalamus-harness".into(),
                }),
                "pi",
                &["tool-result/v1".into()],
            );
            bind(&Some(Principal::Direct), "aft-gh-shim", &[]);
            bind(
                &principal,
                "opencode",
                &[
                    "a".into(),
                    "b".into(),
                    "c".into(),
                    "d".into(),
                    "e".into(),
                    "f".into(),
                    "g".into(),
                    "h".into(),
                    "held-reply/v1".into(),
                    "tool-result/v1".into(),
                ],
            );
        });
        let opened: Vec<_> = lines
            .iter()
            .filter(|line| line.starts_with("INFO subc opened a route "))
            .collect();
        assert_eq!(opened.len(), 3, "successful non-shim binds: {lines:?}");
        for field in [
            "route=7@1",
            "module=aft",
            "path=.",
            "harness=opencode",
            "principal=reserved:opencode",
            "scope=none",
            "consumer_capabilities=usual",
        ] {
            assert!(opened[0].contains(field), "missing {field}: {}", opened[0]);
        }
        assert!(opened[1].contains("harness=pi"));
        assert!(opened[1].contains("consumer_capabilities=[\"tool-result/v1\"]"));
        assert!(opened[2].contains("consumer_capabilities_total=10"));
        assert!(opened[2].contains("held_reply_v1=true"));
        assert!(opened[2].contains("[\"a\", \"b\", \"c\", \"d\", \"e\", \"f\", \"g\", \"h\"]"));
        assert!(
            lines.iter().any(|line| {
                line.starts_with("DEBUG subc opened a GitHub shim route ")
                    && line.contains("harness=aft-gh-shim")
            }),
            "{lines:?}"
        );
        assert!(!lines.iter().any(|line| line.starts_with("INFO ")
            && (line.contains("harness=aft-gh-shim") || line.contains("harness=mcp"))));
    }
}
