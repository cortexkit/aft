use super::*;

pub(super) fn provider_read(
    operation: &str,
    body: Value,
    identity: &RouteIdentity,
    ctx: &AppContext,
    executor: &Arc<Executor>,
    overrides: &tool_provider::text_overrides::Registry,
) -> Result<Value, ErrorBody> {
    match operation {
        "role.describe" => Ok(tool_provider::describe_with_overrides(overrides)),
        "tool.views" => tool_views::answer(body),
        op if op.starts_with("grants.") && ctx.database_runtime_initializing() => Err(
            ErrorBody::new("grants_unavailable", "scope persistence unavailable"),
        ),
        op if op.starts_with("grants.") => {
            access_grants::operation(body, op, identity, ctx, |scope, path| {
                permissions::stop_folder_tasks(executor, scope, path);
            })
        }
        _ => {
            let mut answer = remote_policy::catalog_with_overrides(body, identity, ctx, overrides)?;
            tool_dispatch::harness_display::decorate_catalog(
                identity.harness_display(),
                &mut answer,
            );
            Ok(answer)
        }
    }
}

pub(super) fn is_occipital(principal: Option<&Principal>) -> bool {
    matches!(principal, Some(Principal::Reserved { module_id }) if module_id == "occipital")
}

/// Occipital binds its own management route, even when it is also the
/// discovered display reader. A display read admitted here must still pass
/// the reader authorization in `rich_ui::display::read`.
pub(super) fn admit_occipital_route(body: Option<&Value>) -> Result<(), ErrorBody> {
    let admitted = body.is_some_and(|body| {
        matches!(
            body.get("op")
                .or_else(|| body.get("name"))
                .and_then(Value::as_str),
            Some(
                "role.describe"
                    | "tool.views"
                    | "tool.catalog"
                    | cortexkit_role_tool_display::DISPLAY_READ
            )
        )
    });
    if admitted {
        Ok(())
    } else {
        Err(ErrorBody::new(
            "route_not_admitted",
            "Occipital's AFT management route serves only display reads and provider metadata",
        ))
    }
}

pub(super) fn log_management_refusal(
    identity: &ManagementIdentity,
    frame: &Frame,
    error: &ErrorBody,
) {
    let body = serde_json::from_slice::<Value>(&frame.body).ok();
    let operation = body.as_ref().and_then(|body| {
        body.get("method")
            .or_else(|| body.get("op"))
            .or_else(|| body.get("name"))
            .and_then(Value::as_str)
    });
    let admission = match &identity.admission {
        ManagementAdmission::FirstParty => "FirstParty",
        ManagementAdmission::FlowOnly => "FlowOnly",
        ManagementAdmission::PermissionsOnly => "PermissionsOnly",
        ManagementAdmission::ShellScanOnly => "ShellScanOnly",
        ManagementAdmission::ShellsOnly => "ShellsOnly",
        ManagementAdmission::DisplayOnly => "DisplayOnly",
        ManagementAdmission::Occipital => "Occipital",
        ManagementAdmission::RemoteTools(_) => "RemoteTools",
        ManagementAdmission::ProjectFree { .. } => "ProjectFree",
    };
    log::warn!(
        "subc management request refused: operation={operation:?} admission={admission} channel={} epoch={} code={} field={:?} preset={:?}",
        frame.header.channel,
        frame.header.epoch,
        error.code,
        cortexkit_role_tool_provider::errors::invalid_request_field(error),
        body.as_ref().and_then(|body| {
            let arguments = body.get("arguments").unwrap_or(body);
            arguments.get("preset").and_then(Value::as_str)
        }),
    );
}

fn metadata_catalog(
    mut arguments: Value,
    admission: &ManagementAdmission,
    overrides: &tool_provider::text_overrides::Registry,
) -> Result<Value, ErrorBody> {
    let routing = if matches!(admission, ManagementAdmission::ProjectFree { .. }) {
        let preset = arguments
            .get("preset")
            .and_then(Value::as_str)
            .unwrap_or("head")
            .to_owned();
        Some(remote_policy::take_catalog_routing_params(
            &mut arguments,
            &preset,
            None,
        )?)
    } else {
        None
    };
    let (request, preset) = tool_provider::validate_catalog_request(arguments)?;
    let selected = overrides.resolve(&request)?;
    if let Some(params) = routing.filter(|_| preset == tool_provider::CatalogPreset::Worker) {
        // The project-free preview checks the shape; the project route authorizes sibling paths.
        remote_policy::decode_catalog_worker_routing(&params)?;
        if let Some(paths) = params.get("allow_paths") {
            access_grants::validate(paths, None, None)?;
        }
    }
    let head = tool_provider::HeadSettings {
        // A hashline catalog needs a session record to decode later edits, and
        // a route without a project has none.
        hashline: false,
        ..overrides.user_head()
    };
    tool_provider::catalog_for_route_with_override(
        request,
        preset,
        &[],
        false,
        (false, false),
        crate::config::DEFAULT_BASH_WORKER_WAIT_MAX_MS,
        (false, false, false, ""),
        head,
        selected.as_ref(),
    )
    .map(|rendered| rendered.answer)
}

/// Metadata needs no project. Only rootless provider routes also retain the
/// custodian feed; Occipital's explicit management route has no custody access.
pub(super) async fn handle_metadata_route_request(
    tx: &WriterSender,
    frame: &Frame,
    metrics: &Arc<DispatchPathMetrics>,
    identity: &ManagementIdentity,
    shared_app: &Arc<App>,
    storage_dir: &Path,
) -> Result<(), SubcError> {
    let mut body = serde_json::from_slice::<Value>(&frame.body).unwrap_or(Value::Null);
    let operation = body
        .get("op")
        .or_else(|| body.get("name"))
        .and_then(Value::as_str)
        .map(str::to_owned);
    let arguments = if body.get("op").is_some() {
        body.as_object_mut().unwrap().remove("op");
        body
    } else {
        body.get("arguments").cloned().unwrap_or_else(|| json!({}))
    };
    if let Some(op @ ("late_results" | "late_results.ack")) = operation.as_deref() {
        if let ManagementAdmission::ProjectFree {
            model_only,
            held_updates,
            harness_display,
            ..
        } = &identity.admission
        {
            tool_provider::project_free_custody(
                tx,
                frame,
                metrics,
                shared_app.clone(),
                storage_dir.join("aft.db"),
                op,
                arguments,
                principal_label(&identity.principal),
                *model_only,
                *held_updates,
                *harness_display,
            );
            return Ok(());
        }
    }
    let overrides = &metrics.text_overrides;
    let result = match operation.as_deref() {
        Some("role.describe") => Ok(tool_provider::describe_with_overrides(overrides)),
        Some("tool.views") => tool_views::answer(arguments),
        Some("tool.catalog") => {
            metadata_catalog(arguments, &identity.admission, overrides).map(|mut answer| {
                if let ManagementAdmission::ProjectFree {
                    harness_display, ..
                } = &identity.admission
                {
                    tool_dispatch::harness_display::decorate_catalog(*harness_display, &mut answer);
                }
                answer
            })
        }
        _ => match &identity.admission {
            ManagementAdmission::ProjectFree {
                workdir,
                legacy_root,
                ..
            } => Err(project_folder_refusal(
                PROJECT_REQUIRED_CODE,
                workdir.as_deref(),
                legacy_root.as_deref(),
                route_key(frame.header.channel, frame.header.epoch),
                frame.header.corr,
            )),
            _ => Err(ErrorBody::new(
                "route_not_admitted",
                "not a metadata operation",
            )),
        },
    };
    match result {
        Err(error) => {
            log_management_refusal(identity, frame, &error);
            send_provider_error(tx, metrics, frame, error).await
        }
        Ok(answer) => {
            let response = Frame::build_with_version(
                frame.header.ver,
                FrameType::Response,
                frame.header.flags,
                frame.header.channel,
                frame.header.epoch,
                frame.header.corr,
                serde_json::to_vec(&answer).map_err(SubcError::Json)?,
            )
            .map_err(SubcError::FrameBuild)?;
            send_reliable_writer_frame(tx, metrics, response, "provider metadata").await
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::test_support::{inspect_context, route_identity, test_ctx, test_root};
    use super::*;

    fn project_free_admission() -> ManagementAdmission {
        ManagementAdmission::ProjectFree {
            workdir: None,
            legacy_root: None,
            model_only: false,
            held_updates: false,
            harness_display: None,
        }
    }

    async fn project_free_catalog(
        arguments: Value,
        app: &Arc<App>,
        storage: &Path,
    ) -> Result<Value, Value> {
        let frame = Frame::build(
            FrameType::Request,
            control_flags(),
            41,
            1,
            1,
            serde_json::to_vec(&json!({"name":"tool.catalog","arguments":arguments})).unwrap(),
        )
        .unwrap();
        let identity = ManagementIdentity {
            admission: project_free_admission(),
            ..Default::default()
        };
        let (tx, mut rx) = mpsc::channel(1);
        handle_metadata_route_request(
            &tx,
            &frame,
            &Arc::new(DispatchPathMetrics::new()),
            &identity,
            app,
            storage,
        )
        .await
        .unwrap();
        drop(tx);
        let response = rx.recv().await.expect("metadata route must reply");
        let body = serde_json::from_slice(&response.body).unwrap();
        match response.header.ty {
            FrameType::Response => Ok(body),
            FrameType::Error => Err(body),
            other => panic!("unexpected reply type {other:?}"),
        }
    }

    #[test]
    fn project_free_catalog_refuses_allow_paths_without_resolving_them() {
        use crate::policy_path::path_probe::{self, Kind};

        let storage = tempfile::tempdir().unwrap();
        let path = storage.path().join("missing-grant-target");
        let body = json!({
            "preset": "worker",
            "params": {"allow_paths": [{"path": path, "mode": "read"}]}
        });
        let error = path_probe::capture(
            |kind, path| {
                assert_ne!(kind, Kind::Resolve, "unexpected resolution of {path:?}");
            },
            || metadata_catalog(body, &project_free_admission(), &Default::default()),
        )
        .unwrap_err();
        assert_eq!(error.code, "plan_param_refused");
        assert_eq!(error.message, "allow_paths[0]: head_policy_unknown");
        assert_eq!(
            error.detail,
            Some(
                json!({"param":"allow_paths", "index":0, "path":path, "reason":"head_policy_unknown"})
            ),
        );
    }

    #[test]
    fn project_free_catalog_follows_the_persons_own_settings() {
        let dir = tempfile::tempdir().unwrap();
        let (_dir, root) = test_root("project-free-user-settings");
        let ctx = inspect_context(root.as_path());
        let bind = route_identity(&root, "project-free-user-settings");
        let fetch = |body: Value, overrides: &_| {
            metadata_catalog(body, &project_free_admission(), overrides).unwrap()
        };
        let model = json!({"params":{"model":{"provider":"example","model":"example-model"}}});
        let watch = json!("bash_watch");
        for (settings, background) in [
            (json!({}), true),
            (json!({"bash":{"background":true}}), true),
            (json!({"bash":{"background":false}}), false),
            (json!({"edit_mode":"hashline"}), true),
        ] {
            let file = dir.path().join("aft.jsonc");
            std::fs::write(&file, settings.to_string()).unwrap();
            let user = crate::subc_config::catalog_user_config(Some(&file)).unwrap();
            let overrides = Arc::new(tool_provider::text_overrides::Registry::default());
            overrides.configure(&user);
            ctx.update_config(|config| {
                config.experimental_bash_background = user.experimental_bash_background;
                config.experimental_bash_rewrite = user.experimental_bash_rewrite;
            });

            for answer in [
                fetch(model.clone(), &overrides),
                remote_policy::catalog(model.clone(), &bind, &ctx).unwrap(),
            ] {
                let names = catalog_tool_names(&answer);
                let offered = names.as_array().unwrap().contains(&watch);
                assert_eq!(offered, background, "{settings}: {names}");
            }
            for preset in ["head", "worker", "reader"] {
                let body = json!({"preset":preset});
                assert_eq!(
                    fetch(body.clone(), &overrides),
                    fetch(body, &Default::default()),
                    "{settings} {preset}"
                );
            }
        }
    }

    #[tokio::test]
    async fn head_plan_preflight_matches_the_model_only_catalog() {
        let storage = tempfile::tempdir().unwrap();
        let app = test_ctx().app();
        let model = json!({"provider":"example","model":"example-model"});
        for explicit_head in [true, false] {
            let mut plain = json!({"params":{"model":model}});
            let mut preflight = json!({"params":{
                "behavior":"interactive", "model":model, "scope":"all", "tool_descs":"full",
            }});
            if explicit_head {
                plain["preset"] = json!("head");
                preflight["preset"] = json!("head");
            }
            let baseline = project_free_catalog(plain, &app, storage.path())
                .await
                .unwrap();
            let answer = project_free_catalog(preflight.clone(), &app, storage.path())
                .await
                .unwrap();
            assert!(answer == baseline, "routing hints changed the catalog");
            preflight["params"]["host"] = json!("prefrontal");
            preflight["params"]["mode"] = json!("ask");
            let answer = project_free_catalog(preflight, &app, storage.path())
                .await
                .unwrap();
            assert!(answer == baseline, "host or mode changed the catalog");
        }
        assert!(!storage.path().join("aft.db").exists());
    }

    #[tokio::test]
    async fn unscoped_and_project_free_catalog_refuse_the_same_invalid_params() {
        let (_dir, root) = test_root("catalog-parity");
        let ctx = inspect_context(root.as_path());
        let bind = route_identity(&root, "catalog-parity");
        let storage = tempfile::tempdir().unwrap();
        for (preset, field, value, reason) in [
            (
                "head",
                "behavior",
                json!("automatic"),
                "unsupported behavior value \"automatic\"",
            ),
            (
                "head",
                "tool_descs",
                json!(false),
                "unsupported tool_descs value false",
            ),
            (
                "reader",
                "scope",
                json!("all"),
                "unsupported scope value \"all\"",
            ),
            ("head", "host", json!(""), "unsupported host value \"\""),
            (
                "head",
                "mode",
                json!("always"),
                "unsupported mode value \"always\"",
            ),
            (
                "head",
                "not_a_key",
                json!(true),
                "unsupported catalog parameter",
            ),
        ] {
            let body = json!({"preset":preset,"params":{field:value}});
            let route_error = remote_policy::catalog(body.clone(), &bind, &ctx).unwrap_err();
            let metadata_error = project_free_catalog(body, &ctx.app(), storage.path())
                .await
                .unwrap_err();
            let expected = cortexkit_role_tool_provider::errors::invalid_request(
                &format!("params.{field}"),
                reason,
            );
            assert_eq!(metadata_error, serde_json::to_value(expected).unwrap());
            assert_eq!(metadata_error, serde_json::to_value(route_error).unwrap());
        }
    }

    fn catalog_tool_names(reply: &Value) -> Value {
        Value::Array(
            reply["tools"]
                .as_array()
                .unwrap()
                .iter()
                .map(|tool| tool["name"].clone())
                .collect(),
        )
    }

    #[tokio::test]
    async fn catalog_tools_vectors_match_project_and_project_free_routes() {
        use cortexkit_role_tool_provider::vectors::CATALOG_TOOLS_JSON;

        let vectors: Value = serde_json::from_str(CATALOG_TOOLS_JSON).unwrap();
        // Use three real reader tools in provider order in place of the vector's
        // example tools. Leave unserved names and malformed values unchanged.
        let translate = |names: &Value| {
            if let Some(names) = names.as_array() {
                Value::Array(
                    names
                        .iter()
                        .map(|name| match name.as_str() {
                            Some("example_read") => json!("read"),
                            Some("example_write") => json!("grep"),
                            Some("example_find") => json!("glob"),
                            _ => name.clone(),
                        })
                        .collect(),
                )
            } else {
                names.clone()
            }
        };
        let (_dir, root) = test_root("catalog-tools-vectors");
        let ctx = inspect_context(root.as_path());
        let bind = route_identity(&root, "catalog-tools-vectors");
        let storage = tempfile::tempdir().unwrap();
        let app = ctx.app();
        let full = remote_policy::catalog(json!({"preset":"reader"}), &bind, &ctx).unwrap();
        let cases = [
            &vectors["accept"],
            &vectors["refuse"],
            &vectors["omit"]["accept"],
            &vectors["omit"]["refuse"],
        ];
        for case in cases
            .into_iter()
            .flat_map(|cases| cases.as_array().unwrap())
            .chain(std::iter::once(&vectors["unserved"]))
        {
            let label = &case["name"];
            let mut params = case["params"].clone();
            for key in ["tools", "direct"] {
                if let Some(names) = params.get_mut(key) {
                    *names = translate(names);
                }
            }
            let request = json!({
                "preset":"reader", "params":params, "system_text":{"preset":"reader"},
            });
            let project = remote_policy::catalog(request.clone(), &bind, &ctx)
                .map_err(|error| serde_json::to_value(error).unwrap());
            let metadata = project_free_catalog(request, &app, storage.path()).await;
            assert_eq!(metadata, project, "{label}");
            if let Some(expected) = case.get("error") {
                let error = metadata.unwrap_err();
                assert_eq!(error["code"], expected["code"], "{label}");
                assert_eq!(
                    error["detail"]["field"], expected["detail"]["field"],
                    "{label}"
                );
            } else {
                let reply = metadata.unwrap();
                let expected = if params.get("tools").is_some() {
                    translate(&case["selected"])
                } else {
                    let names = catalog_tool_names(&full);
                    let vector_tools = translate(&case["selected"]);
                    let vector_tools = vector_tools.as_array().unwrap();
                    let actual: Vec<_> = names
                        .as_array()
                        .unwrap()
                        .iter()
                        .filter(|name| vector_tools.contains(name))
                        .collect();
                    assert_eq!(actual, vector_tools.iter().collect::<Vec<_>>(), "{label}");
                    names
                };
                assert_eq!(catalog_tool_names(&reply), expected, "{label}");
                let mut expected = expected;
                expected
                    .as_array_mut()
                    .unwrap()
                    .sort_by(|left, right| left.as_str().cmp(&right.as_str()));
                assert_eq!(reply["system_text"]["tool_names"], expected, "{label}");
                assert_eq!(reply.get("omitted"), case.get("omitted"), "{label}");
            }
        }
    }

    #[tokio::test]
    async fn stale_catalog_plan_keeps_all_other_tools_and_guides() {
        let storage = tempfile::tempdir().unwrap();
        let app = test_ctx().app();
        let mut request = json!({"preset":"reader", "system_text":{"preset":"reader"}});
        let full = project_free_catalog(request.clone(), &app, storage.path())
            .await
            .unwrap();
        request["params"] = json!({"tools":catalog_tool_names(&full)});
        let clean = project_free_catalog(request.clone(), &app, storage.path())
            .await
            .unwrap();
        assert_eq!(clean["tools"], full["tools"]);
        assert!(!clean["capability_guides"].as_object().unwrap().is_empty());
        assert!(clean.get("omitted").is_none());

        request["params"]["tools"]
            .as_array_mut()
            .unwrap()
            .insert(1, json!("retired_tool"));
        let strict = project_free_catalog(request.clone(), &app, storage.path())
            .await
            .unwrap_err();
        assert_eq!(strict["code"], "invalid_request");
        assert_eq!(strict["detail"]["field"], "params.tools[1]");
        assert_eq!(
            strict["message"],
            "this request does not serve the named tool"
        );

        request["params"]["tools_missing"] = json!("omit");
        let mut reply = project_free_catalog(request.clone(), &app, storage.path())
            .await
            .unwrap();
        assert_eq!(
            reply.as_object_mut().unwrap().remove("omitted"),
            Some(json!(["retired_tool"]))
        );
        assert_eq!(reply, clean);

        request["digest_only"] = json!(true);
        let digest = project_free_catalog(request, &app, storage.path())
            .await
            .unwrap();
        assert_eq!(
            digest,
            json!({"generation":clean["generation"], "catalog_digest":clean["catalog_digest"]})
        );
    }

    #[tokio::test]
    async fn worker_plan_policy_params_match_unscoped_routes_by_preset() {
        let (_dir, root) = test_root("catalog-policy-parity");
        let sibling = root.as_path().join("sibling");
        std::fs::create_dir_all(sibling.join(".git")).unwrap();
        let ctx = inspect_context(root.as_path());
        let bind = route_identity(&root, "catalog-policy-parity");
        let storage = tempfile::tempdir().unwrap();
        let app = ctx.app();
        for preset in ["head", "reader", "worker"] {
            let baseline = project_free_catalog(json!({"preset":preset}), &app, storage.path())
                .await
                .unwrap();
            for (field, value, worker_accepts) in [
                ("remote_exec", json!({"enabled":true}), true),
                ("remote_exec", json!({"enabled":"yes"}), false),
                ("siblings", json!([sibling]), true),
                ("siblings", json!(["relative"]), false),
                ("allow_paths", json!([]), true),
                (
                    "allow_paths",
                    json!([{ "path":sibling, "mode":"read" }]),
                    false,
                ),
                ("allow_paths", json!(true), false),
                ("confine", json!("root"), false),
                ("confine", json!(true), false),
            ] {
                let body = json!({"preset":preset,"params":{field:value}});
                let route = remote_policy::catalog(body.clone(), &bind, &ctx)
                    .map_err(|error| serde_json::to_value(error).unwrap());
                let metadata = project_free_catalog(body.clone(), &app, storage.path()).await;
                assert_eq!(metadata.as_ref().err(), route.as_ref().err(), "{body}");
                assert_eq!(
                    metadata.is_ok(),
                    preset == "worker" && worker_accepts,
                    "{body}"
                );
                if let Ok(answer) = metadata {
                    assert_eq!(answer, baseline, "{body}");
                }
            }
        }

        let missing = root.as_path().join("missing");
        let body = json!({"preset":"worker","params":{"siblings":[missing]}});
        assert!(remote_policy::catalog(body.clone(), &bind, &ctx).is_err());
        assert!(project_free_catalog(body, &app, storage.path())
            .await
            .is_ok());
    }
}
