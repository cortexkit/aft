use super::*;

#[tokio::test]
async fn health_summary_startup_reasons_appear_on_the_wire_without_changing_status() {
    use startup::{FirstViewError, Waiting};
    let request = frame(FrameType::Request, 7, json!({"op":"health.check"}));
    let list = crate::subc::cause_list();
    for (error, reason, words, code) in [
        (
            Waiting::ForSettings.into(),
            "waiting_for_settings",
            "is starting",
            "starting",
        ),
        (
            Waiting::CatalogStarting.into(),
            "settings_catalog_starting",
            "is starting",
            "starting",
        ),
        (
            Waiting::RequestFailed.into(),
            "settings_request_failed",
            "trying by itself",
            "service_setup_unfinished",
        ),
        (
            Waiting::CatalogUnavailable.into(),
            "settings_catalog_unavailable",
            "trying by itself",
            "service_setup_unfinished",
        ),
        (
            Waiting::NoApprovedConfig.into(),
            "no_approved_config",
            "review and approve",
            "first_settings_wait_for_approval",
        ),
        (
            Waiting::InvalidSettingsView.into(),
            "invalid_settings_view",
            "don't agree",
            "settings_disagree",
        ),
        (
            Waiting::UnknownProject.into(),
            "unknown_project",
            "don't agree",
            "settings_disagree",
        ),
        (
            Waiting::DeclarationUnavailable.into(),
            "settings_declaration_unavailable",
            "Restart CortexKit",
            "tools_not_ready",
        ),
        (
            Waiting::ApplyFailed.into(),
            "settings_apply_failed",
            "Restart CortexKit",
            "tools_not_ready",
        ),
        (
            Waiting::StorageUnavailable.into(),
            "settings_storage_unavailable",
            "can't use its data folder",
            "data_folder_unusable",
        ),
        (
            FirstViewError::Refused("schema_invalid".into()),
            "schema_invalid",
            "don't agree",
            "settings_disagree",
        ),
    ] {
        let reply = startup::pre_ready_reply(&request, None, &error)
            .await
            .unwrap()
            .unwrap();
        let health: Value = serde_json::from_slice(&reply.body).unwrap();
        assert_eq!(health["status"], "degraded", "{reason}");
        assert_eq!(health["metrics"]["settings"]["reason"], reason);
        let causes = cortexkit_causes::Causes::from_object(&health).unwrap();
        assert_eq!(causes.len(), 1);
        assert_eq!(causes.first().code, code);
        list.allows(causes.first()).unwrap();
        let summary = health["summary"].as_str().expect(reason);
        assert!(summary.contains(words), "{reason}: {summary}");
        super::super::health::summary::assert_valid_text(summary);
        if reason == "schema_invalid" {
            assert_eq!(health["detail"], "AFT is not ready because Subconscious refused its settings request (schema_invalid).");
            assert!(!summary.contains(reason));
        }
    }
}
use serde::de::DeserializeOwned;

#[tokio::test]
async fn settings_refresh_publishes_text_overrides_without_any_bound_roots() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("bench.json");
    std::fs::write(&path, br#"{"v":1}"#).unwrap();
    let (writer, mut written) = mpsc::channel(16);
    let replies = readiness::PendingControlReplies::default();
    let metrics = Arc::new(DispatchPathMetrics::new());
    let control = readiness::DaemonControl::new(
        writer,
        metrics.clone(),
        PROTOCOL_VERSION,
        vec![],
        replies.clone(),
        2,
    );
    let executor = Arc::new(Executor::new());
    let view = |generation, effective| {
        ConfigView::new(
            generation,
            effective,
            Default::default(),
            vec![],
            ConfigStatus::Active,
        )
    };
    let initial = view(1, json!({}));
    let session = Session::new(
        Arc::new(Schema::new(crate::config_live::schema::settings_declaration()).unwrap()),
        crate::subc::test_support::test_ctx(),
        validate_user(&initial.effective).unwrap(),
        initial,
        false,
    );
    for (generation, effective) in [
        (2, json!({"dev":{"text_overrides":{"bench":path}}})),
        (3, json!({})),
    ] {
        let daemon = async {
            let (corr, _) = next(&mut written).await;
            let next_view = view(generation, effective);
            assert!(replies.resolve(frame(
                FrameType::Response,
                corr,
                json!(ConfigGetReply::new(Some(next_view), None))
            )));
        };
        let (result, ()) = tokio::time::timeout(Duration::from_secs(30), async {
            tokio::join!(session.refresh(&control, &executor), daemon)
        })
        .await
        .unwrap();
        result.unwrap();
        let status = metrics.text_overrides.status();
        if generation == 2 {
            let status = status.unwrap();
            assert_eq!(status[0]["name"], "bench");
            assert_eq!(status[0]["valid"], true);
        } else {
            assert!(status.is_none());
        }
    }
}

#[test]
fn settings_declaration_accepts_a_missing_synapse_model_for_discovery() {
    use ::subc_config::{Layer, LayerValue, Schema, ValidationContext};

    let schema = Schema::new(crate::config_live::schema::settings_declaration()).unwrap();
    let tuple = schema
        .review_tuple(
            &[LayerValue::new(
                Layer::User,
                json!({"semantic": {"backend": "synapse"}}),
            )],
            &ValidationContext::default(),
        )
        .unwrap();
    assert!(tuple.effective.pointer("/semantic/model").is_none());
    assert!(validate_user(&tuple.effective).is_ok());
}

#[test]
fn settings_head_default_from_the_daemon_is_not_an_explicit_profile() {
    use ::subc_config::{Layer, LayerValue, Schema, ValidationContext};
    use aft_base::config::SandboxMode;

    let schema = Schema::new(crate::config_live::schema::settings_declaration()).unwrap();
    let context = ValidationContext::default();
    for (input, mode, explicit) in [
        (json!({}), SandboxMode::Off, false),
        (
            json!({"sandbox":{"profile":{"head":"credentials"}}}),
            SandboxMode::Credentials,
            true,
        ),
        (
            json!({"sandbox":{"profile":{"head":"off"}}}),
            SandboxMode::Off,
            true,
        ),
    ] {
        let tuple = schema
            .review_tuple(&[LayerValue::new(Layer::User, input)], &context)
            .unwrap();
        let tier = validate_effective(&tuple.effective, &tuple.sources).unwrap();
        let sandbox = resolve_daemon_user_tier(&tier).config.sandbox;
        assert_eq!(sandbox.profile.head, mode);
        assert_eq!(sandbox.profile_explicit.head, explicit);
    }
}

/// The service lists AFT's default engine among the settings, too. Only an
/// engine that the person chose keeps AFT's own small model out.
#[test]
fn settings_default_search_engine_from_the_daemon_is_not_an_explicit_choice() {
    use ::subc_config::{Layer, LayerValue, Schema, ValidationContext};
    use aft_base::config::SemanticBackend;

    let schema = Schema::new(crate::config_live::schema::settings_declaration()).unwrap();
    for (input, fallback) in [
        (json!({}), true),
        (json!({"semantic": {"max_files": 10}}), true),
        (json!({"semantic": {"backend": "synapse"}}), false),
    ] {
        let tuple = schema
            .review_tuple(
                &[LayerValue::new(Layer::User, input)],
                &ValidationContext::default(),
            )
            .unwrap();
        assert_eq!(tuple.effective["semantic"]["backend"], "synapse");
        let tier = validate_effective(&tuple.effective, &tuple.sources).unwrap();
        let semantic = resolve_daemon_user_tier(&tier).config.semantic;
        assert_eq!(semantic.backend, SemanticBackend::Synapse);
        assert_eq!(semantic.synapse_builtin_fallback, fallback);
    }
}

#[test]
fn settings_legacy_outside_project_overrides_defaults_but_not_explicit_values() {
    use ::subc_config::{Layer, LayerValue, Schema, ValidationContext};
    use aft_base::config::OutsideProject;

    let schema = Schema::new(crate::config_live::schema::settings_declaration()).unwrap();
    for (explicit, legacy, expected) in [
        (None, true, OutsideProject::Refuse),
        (None, false, OutsideProject::Ask),
        (Some("ask"), true, OutsideProject::Ask),
        (Some("ask_to_change"), true, OutsideProject::AskToChange),
        (Some("allow"), true, OutsideProject::Allow),
    ] {
        let mut block = json!({"restrict_to_project_root": legacy});
        if let Some(value) = explicit {
            block["file_access"] = json!({"outside_project": value});
        }
        let mut user = block.clone();
        user["harnesses"] = json!({"mcp:test/root": block});
        let tuple = schema
            .review_tuple(
                &[LayerValue::new(Layer::User, user)],
                &ValidationContext::default(),
            )
            .unwrap();
        let view = ConfigView::new(
            0,
            tuple.effective,
            tuple.sources,
            vec![],
            ConfigStatus::Unstamped,
        );
        let (tier, config) = resolve_user(&view).unwrap();
        assert_eq!(config.file_access.outside_project, expected);
        let resolved: Value = serde_json::from_str(&tier.doc).unwrap();
        let harness = &resolved["harnesses"]["mcp:test/root"];
        assert!(harness.get("restrict_to_project_root").is_none());
        assert_eq!(harness["file_access"]["outside_project"], json!(expected));
    }
}

#[test]
fn settings_declaration_accepts_vault_references_but_not_literal_api_keys() {
    use ::subc_config::{Layer, LayerValue, RefusalCode, Schema, ValidationContext};

    let schema = Schema::new(crate::config_live::schema::settings_declaration()).unwrap();
    let review = |layer, document| {
        schema.review_tuple(
            &[LayerValue::new(layer, document)],
            &ValidationContext::default(),
        )
    };
    let reference = json!({
        "semantic": {"api_key": "{vault:apikey:embed}"},
        "search": {"rerank": {"api_key": "{vault:apikey:rank}"}}
    });
    let user = review(Layer::User, reference.clone()).unwrap();
    assert_eq!(
        user.effective.pointer("/semantic/api_key"),
        reference.pointer("/semantic/api_key")
    );
    assert_eq!(
        user.effective.pointer("/search/rerank/api_key"),
        reference.pointer("/search/rerank/api_key")
    );
    assert!(validate_user(&user.effective).is_ok());

    let project = ValidationContext::new("aft", Some("test-root".into()));
    assert!(schema
        .validate_layer(Layer::Project, &json!({"format_on_edit": true}), &project)
        .is_ok());
    for (document, path) in [
        (
            json!({"semantic": reference["semantic"]}),
            "/semantic/api_key",
        ),
        (
            json!({"search": reference["search"]}),
            "/search/rerank/api_key",
        ),
    ] {
        let refusal = schema
            .validate_layer(Layer::Project, &document, &project)
            .unwrap_err();
        assert_eq!(refusal.code, RefusalCode::LayerForbidden);
        assert_eq!(refusal.path, path);
    }

    let literal = json!({"semantic": {"api_key": "canary-literal-api-key"}});
    assert!(validate_user(&literal).is_err());
    let refusal = schema
        .validate_layer(Layer::User, &literal, &ValidationContext::default())
        .unwrap_err();
    assert_eq!(refusal.path, "/semantic/api_key");
    assert!(!format!("{refusal:?}").contains("canary-literal-api-key"));
}

#[test]
fn settings_do_not_send_a_new_credential_to_the_old_embedding_endpoint() {
    let make_config = |endpoint, credential| {
        resolve_daemon_user_tier(
            &validate_user(&json!({"semantic": {
                "backend": "openai_compatible", "base_url": endpoint, "api_key": credential,
            }}))
            .unwrap(),
        )
        .config
    };
    let initial = make_config("https://embed.one/v1", "{vault:apikey:one}");
    let rotated = make_config("https://embed.one/v1", "{vault:apikey:one-renewed}");
    let relocated = make_config("https://embed.two/v1", "{vault:apikey:two}");
    let live = crate::config_live::apply_live_config(&initial, &rotated, &initial);
    assert!(live.applied.contains(&"semantic.api_key"));
    assert_eq!(live.next.semantic.api_key, rotated.semantic.api_key);
    let deferred = crate::config_live::apply_live_config(&initial, &relocated, &initial);
    assert!(deferred.deferred.contains(&"semantic.api_key"));
    assert_eq!(deferred.next.semantic.api_key, initial.semantic.api_key);
    assert_eq!(deferred.next.semantic.base_url, initial.semantic.base_url);
}

macro_rules! golden {
    ($name:literal) => {
        include_str!(concat!(
            "../../../../aft/tests/fixtures/settings_wire/",
            $name,
            ".json"
        ))
    };
}

fn json_as<T: DeserializeOwned>(json: &str) -> T {
    serde_json::from_str(json).unwrap()
}

fn leaf(kind: &str, default: Value) -> Value {
    let mut leaf = json!({"type":kind,"description":"Fixture value","default":default,"x-ck-apply":"live","x-ck-layers":["user"]});
    if kind == "array" {
        leaf["items"] = json!({"type":"string","description":"Fixture string","default":""});
        leaf["x-ck-apply"] = json!("module_restart");
    }
    leaf
}

pub(super) fn sample_schema() -> Value {
    json!({"$schema":"https://json-schema.org/draft/2020-12/schema","type":"object","unevaluatedProperties":false,"properties":{
        "format_on_edit":leaf("boolean", json!(true)), "disabled_tools":leaf("array", json!([])),
        "formatter_timeout_secs":leaf("integer", json!(30)),
    }})
}

#[test]
fn settings_golden_wire_shapes() {
    let _: ConfigDeclareRequest = json_as(golden!("config_declare_request"));
    let _: ConfigDeclareReply = json_as(golden!("config_declare_reply"));
    let _: ConfigGetRequest = json_as(golden!("config_get_request"));
    let _: ConfigAppliedReply = json_as(golden!("config_applied_reply"));
    let _: ConfigReviewRequest = json_as(golden!("config_review_request"));
    let _: ConfigReviewReply = json_as(golden!("config_review_reply"));
    let changed: ConfigChanged = json_as(golden!("config_changed"));
    let (corr, generation) = (0, changed.generation);
    let hint = frame(FrameType::Push, corr, json_as(golden!("config_changed")));
    let mut no_project: Value = serde_json::from_slice(&hint.body).unwrap();
    no_project.as_object_mut().unwrap().remove("project_id");
    assert!(is_changed(&frame(FrameType::Push, 0, no_project.clone())));
    assert!(!is_changed(&frame(
        FrameType::Request,
        0,
        no_project.clone()
    )));
    assert!(!is_changed(&frame(FrameType::Push, 1, no_project)));
    assert!(generation > 0);

    let mut pending: ConfigGetReply = json_as(golden!("config_get_reply_declaration_pending"));
    let ack: ConfigAppliedRequest = json_as(golden!("config_applied_request_ack"));
    pending.active.as_mut().unwrap().attempt = Some(ack.attempt);
    let view = view_from_reply(pending).unwrap();
    assert_eq!(view.status, ConfigStatus::Active);
    assert!(view.declaration_pending.unwrap().plan_digest.is_some());
    assert_eq!(view.attempt, Some(ack.attempt));
    assert_eq!(view.effective["limit"], 10);
}

#[tokio::test]
async fn settings_review_names_invalid_field_without_echoing_values() {
    let schema = Arc::new(Schema::new(sample_schema()).unwrap());
    let candidate = ConfigLayerSnapshot::file(
        "aft",
        ConfigLayer::User,
        "/config/aft.jsonc",
        Some(br#"{"formatter_timeout_secs":601}"#.to_vec()),
    );
    let request = ConfigReviewRequest::new(0, vec![candidate], None);
    let reply = review::response(&schema, &frame(FrameType::Request, 8, json!(request)))
        .await
        .unwrap()
        .unwrap();
    let response: ConfigReviewReply = serde_json::from_slice(&reply.body).unwrap();
    assert_eq!(reply.header.corr, 8);
    assert!(response.fields.is_empty());
    assert_eq!(response.refusals[0].paths, ["/formatter_timeout_secs"]);
    assert!(!String::from_utf8_lossy(&reply.body).contains("601"));
}

#[tokio::test]
async fn settings_review_checks_the_program_rules_that_the_page_cannot_show() {
    let schema = Arc::new(Schema::new(crate::config_live::schema::settings_declaration()).unwrap());
    let review = |programs: Value| {
        let schema = schema.clone();
        async move {
            let document = json!({"sandbox": {"programs": programs}});
            let candidate = ConfigLayerSnapshot::file(
                "aft",
                ConfigLayer::User,
                "/config/aft.jsonc",
                Some(document.to_string().into_bytes()),
            );
            let request = ConfigReviewRequest::new(0, vec![candidate], None);
            let reply = review::response(&schema, &frame(FrameType::Request, 8, json!(request)))
                .await
                .unwrap()
                .unwrap();
            serde_json::from_slice::<ConfigReviewReply>(&reply.body).unwrap()
        }
    };

    let accepted = review(json!({"docker": "inside", "sudo": "ask"})).await;
    assert!(accepted.refusals.is_empty(), "{:?}", accepted.refusals);
    assert!(accepted
        .fields
        .iter()
        .any(|field| field.path == "/sandbox/programs/docker"));

    for name in ["sudo", "su", "doas", "pkexec"] {
        let refused = review(json!({"docker": "inside", name: "inside"})).await;
        assert!(refused.fields.is_empty());
        assert_eq!(
            refused.refusals[0].paths,
            [format!("/sandbox/programs/{name}")]
        );
        assert_eq!(
            json!(refused.refusals[0])["reasons"],
            json!(["sudo, su, doas and pkexec always ask you first, because they give a command administrator rights. Choose \"Ask me\" for them, or remove the row."])
        );
    }

    let many = (0..201)
        .map(|n| (format!("prog-{n}"), json!("ask")))
        .collect::<serde_json::Map<_, _>>();
    let refused = review(json!(many)).await;
    assert!(refused.refusals[0].paths[0].starts_with("/sandbox/programs"));
}

#[tokio::test]
async fn settings_review_accepts_plugin_settings_in_existing_jsonc() {
    let schema = Arc::new(Schema::new(crate::config_live::schema::settings_declaration()).unwrap());
    let candidate = ConfigLayerSnapshot::file(
        "aft",
        ConfigLayer::User,
        "/config/aft.jsonc",
        Some(
            br#"{
                // Plugin preferences share this file with the module's settings.
                "auto_update": false,
                "pi": {"tool_presentation": "host_default"},
                "format_on_edit": true,
            }"#
            .to_vec(),
        ),
    );
    let request = ConfigReviewRequest::new(0, vec![candidate], None);
    let reply = review::response(&schema, &frame(FrameType::Request, 8, json!(request)))
        .await
        .unwrap()
        .unwrap();
    let response: ConfigReviewReply = serde_json::from_slice(&reply.body).unwrap();
    assert!(response.refusals.is_empty(), "{:?}", response.refusals);
    assert!(response
        .fields
        .iter()
        .any(|field| field.path == "/format_on_edit"));
}

#[tokio::test]
async fn settings_review_classifies_live_and_restart_fields() {
    let schema = Arc::new(Schema::new(sample_schema()).unwrap());
    let candidate = ConfigLayerSnapshot::file(
        "aft",
        ConfigLayer::User,
        "/config/aft.jsonc",
        Some(br#"{"format_on_edit":false,"disabled_tools":["search"]}"#.to_vec()),
    );
    let request = ConfigReviewRequest::new(0, vec![candidate], None);
    let reply = review::response(&schema, &frame(FrameType::Request, 8, json!(request)))
        .await
        .unwrap()
        .unwrap();
    let response: ConfigReviewReply = serde_json::from_slice(&reply.body).unwrap();
    assert!(response.refusals.is_empty());
    for (path, kind) in [
        ("/disabled_tools", ApplyKind::ModuleRestart),
        ("/format_on_edit", ApplyKind::Live),
    ] {
        assert_eq!(
            response
                .fields
                .iter()
                .find(|field| field.path == path)
                .unwrap()
                .apply,
            kind
        );
    }
}

#[tokio::test]
async fn settings_review_classifies_harness_overrides_like_their_root_field() {
    let schema = Arc::new(Schema::new(crate::config_live::schema::settings_declaration()).unwrap());
    let candidate = ConfigLayerSnapshot::file(
        "aft",
        ConfigLayer::User,
        "/config/aft.jsonc",
        Some(
            br#"{"harnesses":{"pi":{"format_on_edit":false,"disabled_tools":["search"]}}}"#
                .to_vec(),
        ),
    );
    let request = ConfigReviewRequest::new(0, vec![candidate], None);
    let reply = review::response(&schema, &frame(FrameType::Request, 8, json!(request)))
        .await
        .unwrap()
        .unwrap();
    let response: ConfigReviewReply = serde_json::from_slice(&reply.body).unwrap();
    assert!(response.refusals.is_empty(), "{:?}", response.refusals);
    for (path, kind) in [
        ("/harnesses/pi/disabled_tools", ApplyKind::ModuleRestart),
        ("/harnesses/pi/format_on_edit", ApplyKind::Live),
    ] {
        let field = response
            .fields
            .iter()
            .find(|field| field.path.starts_with(path))
            .unwrap_or_else(|| panic!("{path} missing from the review"));
        assert_eq!(field.apply, kind, "{path}");
    }
}

#[tokio::test]
async fn settings_review_records_the_cache_choice_as_one_field() {
    let schema = Arc::new(Schema::new(crate::config_live::schema::settings_declaration()).unwrap());
    let request = ConfigReviewRequest::new(0, vec![], None);
    let reply = review::response(&schema, &frame(FrameType::Request, 8, json!(request)))
        .await
        .unwrap()
        .unwrap();
    let reply: ConfigReviewReply = serde_json::from_slice(&reply.body).unwrap();
    assert!(reply.refusals.is_empty());
    let paths: Vec<_> = reply
        .fields
        .iter()
        .filter(|field| field.path.starts_with("/storage/cache_dir"))
        .map(|field| field.path.as_str())
        .collect();
    assert_eq!(paths, ["/storage/cache_dir"]);
}

pub(super) fn frame(kind: FrameType, corr: u64, body: Value) -> Frame {
    Frame::build(
        kind,
        control_flags(),
        0,
        0,
        corr,
        serde_json::to_vec(&body).unwrap(),
    )
    .unwrap()
}

pub(super) async fn incoming(tx: &mpsc::Sender<Result<DecodedFrame, SubcError>>, frame: Frame) {
    tx.send(Ok(DecodedFrame {
        frame,
        phase_trace: PhaseTrace::new(Instant::now()),
        parsed_body: Default::default(),
        confinement: None,
        codemode_policies: None,
        launch_restore: None,
    }))
    .await
    .unwrap();
}

pub(super) async fn next(rx: &mut mpsc::Receiver<WriterFrame>) -> (u64, Value) {
    let frame = rx.recv().await.unwrap();
    (
        frame.header.corr,
        serde_json::from_slice(&frame.body).unwrap(),
    )
}

#[tokio::test]
async fn settings_no_approved_view_never_admits_a_tool_before_ready() {
    tokio::time::timeout(Duration::from_secs(15), exercise_bootstrap())
        .await
        .unwrap();
}

#[tokio::test(start_paused = true)]
async fn readiness_leaves_settings_unready_until_catalog_update_succeeds() {
    let (writer, mut written) = mpsc::channel(8);
    let replies = readiness::PendingControlReplies::default();
    let provides = build_manifest_without(&[]).provides;
    let control = readiness::DaemonControl::new(
        writer,
        Arc::new(DispatchPathMetrics::new()),
        PROTOCOL_VERSION,
        provides.clone(),
        replies.clone(),
        2,
    );
    let view = ConfigView::new(
        1,
        json!({}),
        Default::default(),
        vec![],
        ConfigStatus::Active,
    );
    let session = Arc::new(Session::new(
        Arc::new(Schema::new(crate::config_live::schema::settings_declaration()).unwrap()),
        crate::subc::test_support::test_ctx(),
        validate_user(&view.effective).unwrap(),
        view,
        false,
    ));
    let task = readiness::spawn(
        Arc::new(control),
        readiness::SpawnRole::PlainStart,
        tokio::time::Instant::now(),
        Some(session.clone()),
    );

    tokio::time::timeout(Duration::from_secs(10), async {
        let expected = serde_json::to_value(
            subc_protocol::session::ModuleControlRequestFromModule::CatalogUpdate {
                provides,
                capabilities: None,
                ready: Some(true),
            },
        )
        .unwrap();
        let mut previous = None;
        for attempt in 0..3 {
            let (corr, request) = next(&mut written).await;
            assert_ne!(Some(corr), previous);
            assert_eq!(request, expected);
            assert!(!session.ready());
            match attempt {
                0 => assert!(replies.resolve(frame(
                    FrameType::Error,
                    corr,
                    json!({"code":"busy", "message":"try again"})
                ))),
                1 => (), // Let the attempt time out.
                _ => assert!(replies.resolve(frame(
                    FrameType::Response,
                    corr,
                    json!({"op":"catalog.update"})
                ))),
            }
            previous = Some(corr);
        }
        task.await.unwrap();
    })
    .await
    .unwrap();
    assert!(session.ready());
    assert!(written.try_recv().is_err());
}

async fn exercise_bootstrap() {
    let (writer, mut written) = mpsc::channel(16);
    let (incoming_tx, mut incoming_rx) = mpsc::channel(16);
    let replies = readiness::PendingControlReplies::default();
    let metrics = Arc::new(DispatchPathMetrics::new());
    let control = readiness::DaemonControl::new(
        writer.clone(),
        metrics.clone(),
        PROTOCOL_VERSION,
        build_manifest_without(&[]).provides,
        replies.clone(),
        2,
    );
    let temp = tempfile::tempdir().unwrap();
    let cache = tempfile::tempdir().unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        for dir in [temp.path(), cache.path()] {
            std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        }
    }
    let cache_path = std::fs::canonicalize(cache.path()).unwrap();
    let _volume = crate::walk_boundary::simulated_volumes::simulate(&cache_path, u64::MAX - 301);
    let ctx = Arc::new(AppContext::from_app(
        crate::test_app(),
        crate::config::Config {
            storage_dir: Some(temp.path().join("storage")),
            ..Default::default()
        },
    ));
    let file = temp.path().join("aft.jsonc");
    std::fs::write(&file, r#"{"format_on_edit":true,"disabled_tools":[]}"#).unwrap();
    let mut schema = sample_schema();
    schema["properties"]["storage"] = json!({"type":"object","unevaluatedProperties":false,"properties":{"cache_dir":leaf("string", json!(cache_path))}});
    let declaration = ConfigDeclareRequest::new(schema.clone(), file.to_str().unwrap(), vec![]);
    let (boot, ()) = tokio::join!(
        startup::drive_first_view(
            &control,
            &ctx,
            Some((declaration, Schema::new(schema).unwrap())),
            &mut incoming_rx,
            &replies,
            &writer,
            &metrics
        ),
        async {
            let (corr, declared) = next(&mut written).await;
            assert_eq!(declared["op"], "config.declare");
            assert_eq!(declared["project_dirs"], json!([]));
            incoming(
                &incoming_tx,
                frame(
                    FrameType::Response,
                    corr,
                    json_as(golden!("config_declare_reply")),
                ),
            )
            .await;
            let (corr, get) = next(&mut written).await;
            assert_eq!(get, json_as::<Value>(golden!("config_get_request")));
            incoming(
                &incoming_tx,
                frame(
                    FrameType::Error,
                    corr,
                    json_as(golden!("config_get_error_gated")),
                ),
            )
            .await;

            let rejected = Frame::build(
                FrameType::Request,
                Flags::new(false, Priority::Interactive, false),
                7,
                1,
                40,
                serde_json::to_vec(&json!({"op":"tool.call","name":"search"})).unwrap(),
            )
            .unwrap();
            incoming(&incoming_tx, rejected).await;
            let rejected = written.recv().await.unwrap();
            assert_eq!(rejected.header.ty, FrameType::Error);
            assert_eq!(rejected.header.channel, 7);
            assert_eq!(
                serde_json::from_slice::<Value>(&rejected.body).unwrap()["code"],
                "module_warming"
            );
            incoming(
                &incoming_tx,
                frame(FrameType::Request, 41, json!({"op":"health.check"})),
            )
            .await;
            let (_, health) = next(&mut written).await;
            assert_eq!(health["detail"], WAITING_HEALTH);
            assert_eq!(health["status"], "degraded");
            assert_eq!(health["summary"], "Agent Foundational Toolkit waits for you: review and approve its settings in CortexKit, then its tools start.");
            assert_eq!(
                health["metrics"]["settings"]["reason"],
                "no_approved_config"
            );
            assert!(ctx.config_unpinned().cache_dir.is_none());

            let mut changed = json_as::<Value>(golden!("config_changed"));
            changed.as_object_mut().unwrap().remove("project_id");
            incoming(&incoming_tx, frame(FrameType::Push, 0, changed)).await;
            let (corr, _) = next(&mut written).await;
            let mut active = json_as::<Value>(golden!("config_get_reply_declaration_pending"));
            active["active"]["effective"] = json!({"format_on_edit":false,"disabled_tools":["aft_search"],"storage":{"cache_dir":{"kind":"dir","path":cache_path}}});
            active["active"]["sources"] = json!({"/format_on_edit":"user","/disabled_tools":"user","/storage/cache_dir":"user"});
            active["active"]["layers"] = json!([]);
            active["active"]["attempt"] = json!(39);
            incoming(&incoming_tx, frame(FrameType::Response, corr, active)).await;
            let (corr, catalog) = next(&mut written).await;
            assert_eq!(catalog["op"], "catalog.update", "{catalog}");
            assert_eq!(catalog["ready"], false);
            assert!(!catalog["provides"].to_string().contains("\"aft_search\""));
            assert!(!ctx.config_unpinned().format_on_edit);
            // Windows canonicalization adds a verbatim prefix the stored
            // setting doesn't carry; compare the normalized forms there.
            let stored = ctx.config_unpinned().cache_dir.clone().expect("cache dir");
            #[cfg(windows)]
            let (stored, expected) = (
                crate::windows_path::normalize_windows_path(&stored),
                crate::windows_path::normalize_windows_path(&cache_path),
            );
            #[cfg(not(windows))]
            let expected = cache_path.clone();
            assert_eq!(stored, expected);
            incoming(
                &incoming_tx,
                frame(FrameType::Response, corr, json!({"op":"catalog.update"})),
            )
            .await;
            let (corr, report) = next(&mut written).await;
            let mut expected: Value = json_as(golden!("config_applied_request_ack"));
            expected.as_object_mut().unwrap().remove("project_id");
            expected["generation"] = json!(3);
            expected["attempt"] = json!(39);
            assert_eq!(report, expected);
            incoming(
                &incoming_tx,
                frame(
                    FrameType::Response,
                    corr,
                    json_as(golden!("config_applied_reply")),
                ),
            )
            .await;
        },
    );
    let session = boot.unwrap().ok().unwrap();
    assert!(session.pending());
    let mut report = subc_protocol::session::HealthReport::ok();
    let reason = note_health(&mut report, Some(&session)).reason.unwrap();
    assert_eq!(report.status, subc_protocol::session::HealthStatus::Ok);
    assert!(reason.text().contains("wait for your approval"));
    assert_eq!(report.detail.as_deref(), Some(PENDING_HEALTH));
}

#[tokio::test]
async fn settings_module_declaration_path_refusal_recovers_only_when_approval_is_off() {
    tokio::time::timeout(Duration::from_secs(30), async {
        for stamped in [false, true] {
            let (writer, mut written) = mpsc::channel(16);
            let (incoming_tx, mut incoming_rx) = mpsc::channel(16);
            let replies = readiness::PendingControlReplies::default();
            let metrics = Arc::new(DispatchPathMetrics::new());
            let control = readiness::DaemonControl::new(
                writer.clone(),
                metrics.clone(),
                PROTOCOL_VERSION,
                vec![],
                replies.clone(),
                2,
            );
            let dir = tempfile::tempdir().unwrap();
            let shared = dir.path().join(aft_base::subc_config::USER_CONFIG_NAME);
            let module = dir
                .path()
                .join(aft_base::subc_config::MODULE_USER_CONFIG_NAME);
            std::fs::write(&shared, r#"{"format_on_edit":false}"#).unwrap();
            std::fs::write(&module, r#"{"format_on_edit":true}"#).unwrap();
            let selected =
                aft_base::subc_config::module_user_config_path(&shared, || shared.clone());
            let ctx = Arc::new(AppContext::from_app(
                crate::test_app(),
                crate::config::Config {
                    storage_dir: Some(dir.path().join("storage")),
                    ..Default::default()
                },
            ));
            let (boot, ()) = tokio::join!(
                startup::wait_for_first_view(
                    &control,
                    &ctx,
                    Some(&selected),
                    &mut incoming_rx,
                    &replies,
                    &writer,
                    &metrics
                ),
                async {
                    let (corr, request) = next(&mut written).await;
                    assert_eq!(request["op"], "config.declare");
                    assert_eq!(request["user_file"], module.to_str().unwrap());
                    incoming(
                        &incoming_tx,
                        frame(
                            FrameType::Error,
                            corr,
                            json!({"code":"path_invalid", "message":"unexpected name"}),
                        ),
                    )
                    .await;
                    let (corr, request) = next(&mut written).await;
                    assert_eq!(request["op"], "config.modules");
                    incoming(
                        &incoming_tx,
                        frame(
                            FrameType::Response,
                            corr,
                            json!({"op":"config.modules", "stamped":stamped, "modules":[]}),
                        ),
                    )
                    .await;
                    let (corr, catalog) = next(&mut written).await;
                    assert_eq!(catalog["op"], "catalog.update");
                    incoming(
                        &incoming_tx,
                        frame(FrameType::Response, corr, json!({"op":"catalog.update"})),
                    )
                    .await;
                },
            );
            let session = boot.unwrap().ok().unwrap();
            assert!(!session.project_views);
            assert_eq!(ctx.config_unpinned().format_on_edit, !stamped);
            assert!(
                written.try_recv().is_err(),
                "did not redeclare or ask for an active view"
            );
        }
    })
    .await
    .unwrap();
}

#[tokio::test(start_paused = true)]
async fn settings_first_declaration_timeout_is_retried_without_a_push() {
    tokio::time::timeout(Duration::from_secs(600), async {
        let (writer, mut written) = mpsc::channel(16);
        let (incoming_tx, mut incoming_rx) = mpsc::channel(16);
        let replies = readiness::PendingControlReplies::default();
        let metrics = Arc::new(DispatchPathMetrics::new());
        let control = readiness::DaemonControl::new(
            writer.clone(),
            metrics.clone(),
            PROTOCOL_VERSION,
            vec![],
            replies.clone(),
            2,
        );
        let ctx = Arc::new(AppContext::from_app(
            App::default_shared(),
            crate::config::Config::default(),
        ));
        let schema = sample_schema();
        let declaration = ConfigDeclareRequest::new(schema.clone(), "/config/aft.jsonc", vec![]);
        let (boot, ()) = tokio::join!(
            startup::drive_first_view(
                &control,
                &ctx,
                Some((declaration, Schema::new(schema).unwrap())),
                &mut incoming_rx,
                &replies,
                &writer,
                &metrics
            ),
            async {
                // The first declaration is never answered, so it times out on
                // the paused clock; no `config.changed` push follows.
                let (_, first) = next(&mut written).await;
                assert_eq!(first["op"], "config.declare");
                let (corr, second) = next(&mut written).await;
                assert_eq!(second["op"], "config.declare", "{second}");
                // The daemon may commit the declaration without checking every project's settings.
                let mut declared: Value = json_as(golden!("config_declare_reply"));
                declared["project_scan_incomplete"] = json!(true);
                incoming(&incoming_tx, frame(FrameType::Response, corr, declared)).await;
                let (corr, get) = next(&mut written).await;
                assert_eq!(get, json_as::<Value>(golden!("config_get_request")));
                // A `config_gated` refusal (no approved settings yet) is not
                // transient: the module waits for a `config.changed` push
                // and sends nothing more until the connection closes.
                incoming(
                    &incoming_tx,
                    frame(
                        FrameType::Error,
                        corr,
                        json_as(golden!("config_get_error_gated")),
                    ),
                )
                .await;
                tokio::time::sleep(Duration::from_secs(120)).await;
                assert!(written.try_recv().is_err());
                drop(incoming_tx);
            },
        );
        assert!(matches!(boot, Ok(Err(ModuleLoopExit::ConnectionLost))));
    })
    .await
    .unwrap();
}

#[test]
fn settings_startup_permanent_declare_refusal_waits_for_change_then_recovers() {
    check_permanent_startup_refusal("config.declare", "declaration_order");
}

fn check_permanent_startup_refusal(op: &str, code: &str) {
    let _storage = crate::test_env::without_storage_override();
    let (_, logs) = crate::logging::capture_log_lines(|| {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .start_paused(true)
            .build()
            .unwrap()
            .block_on(permanent_startup_refusal(op, code))
    });
    let expected = format!(
        "ERROR daemon refused a settings startup request operation={op} code={code} detail="
    );
    let refusals: Vec<_> = logs
        .iter()
        .filter_map(|line| line.strip_prefix(&expected))
        .collect();
    assert_eq!(refusals.len(), 1, "{logs:?}");
    assert_eq!(
        serde_json::from_str::<Value>(refusals[0]).unwrap(),
        json!({"path":"/old_setting", "rule":"unknown_key"})
    );
}

async fn permanent_startup_refusal(op: &str, code: &str) {
    tokio::time::timeout(Duration::from_secs(600), async {
        let (writer, mut written) = mpsc::channel(16);
        let (incoming_tx, mut incoming_rx) = mpsc::channel(16);
        let replies = readiness::PendingControlReplies::default();
        let metrics = Arc::new(DispatchPathMetrics::new());
        let control = readiness::DaemonControl::new(
            writer.clone(),
            metrics.clone(),
            PROTOCOL_VERSION,
            vec![],
            replies.clone(),
            2,
        );
        let ctx = crate::subc::test_support::test_ctx();
        assert!(!ctx.config_unpinned().format_on_edit);
        let schema = sample_schema();
        let declaration = ConfigDeclareRequest::new(schema.clone(), "/config/aft.jsonc", vec![]);
        let (boot, ()) = tokio::join!(
            startup::drive_first_view(
                &control,
                &ctx,
                Some((declaration, Schema::new(schema).unwrap())),
                &mut incoming_rx,
                &replies,
                &writer,
                &metrics
            ),
            async {
                let (corr, first) = next(&mut written).await;
                assert_eq!(first["op"], "config.declare");
                let error = ErrorBody::new(code, "settings refused")
                    .with_detail(json!({"path":"/old_setting", "rule":"unknown_key"}));
                incoming(&incoming_tx, frame(FrameType::Error, corr, json!(error))).await;

                tokio::time::sleep(Duration::from_secs(120)).await;
                assert!(
                    written.try_recv().is_err(),
                    "startup retried {op} after {code}"
                );
                incoming(
                    &incoming_tx,
                    frame(FrameType::Request, 41, json!({"op":"health.check"})),
                )
                .await;
                let (_, health) = next(&mut written).await;
                assert_eq!(health["status"], "degraded");
                assert_eq!(
                    health["metrics"]["settings"],
                    json!({"ready": false, "reason": code})
                );
                let line = health["detail"].as_str().unwrap();
                assert!(line.contains(code), "{health}");
                assert!(
                    !line.contains("/old_setting"),
                    "health must name only the code"
                );

                incoming(
                    &incoming_tx,
                    frame(
                        FrameType::Push,
                        0,
                        json!({"op":"config.changed", "generation":4, "fields":["/format_on_edit"]}),
                    ),
                )
                .await;
                let (corr, redeclare) = next(&mut written).await;
                assert_eq!(redeclare, first);
                incoming(
                    &incoming_tx,
                    frame(
                        FrameType::Response,
                        corr,
                        json_as(golden!("config_declare_reply")),
                    ),
                )
                .await;
                let (corr, get) = next(&mut written).await;
                assert_eq!(get, json_as::<Value>(golden!("config_get_request")));
                let mut recovered: Value = json_as(golden!("config_get_reply_first_delivery"));
                recovered["pending"]["effective"] = json!({"format_on_edit":true});
                recovered["pending"]["sources"] = json!({"/format_on_edit":"user"});
                recovered["pending"]["layers"] = json!([]);
                incoming(&incoming_tx, frame(FrameType::Response, corr, recovered)).await;

                let (corr, catalog) = next(&mut written).await;
                assert_eq!(catalog["op"], "catalog.update");
                incoming(
                    &incoming_tx,
                    frame(FrameType::Response, corr, json!({"op":"catalog.update"})),
                )
                .await;
                let (corr, applied) = next(&mut written).await;
                assert_eq!(applied, json_as::<Value>(golden!("config_applied_request_ack")));
                incoming(
                    &incoming_tx,
                    frame(FrameType::Response, corr, json_as(golden!("config_applied_reply"))),
                )
                .await;
            },
        );
        let session = boot.unwrap().ok().expect("startup resumed on config.changed");
        assert!(ctx.config_unpinned().format_on_edit);
        let mut report = subc_protocol::session::HealthReport::ok();
        assert_eq!(note_health(&mut report, Some(&session)).reason, None);
        assert_eq!(report.detail, None);
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn settings_changed_fetches_and_applies_pending_generation_before_ack() {
    tokio::time::timeout(Duration::from_secs(30), async {
        let (writer, mut written) = mpsc::channel(16);
        let replies = readiness::PendingControlReplies::default();
        let metrics = Arc::new(DispatchPathMetrics::new());
        let control = Arc::new(readiness::DaemonControl::new(
            writer.clone(),
            metrics.clone(),
            PROTOCOL_VERSION,
            vec![],
            replies.clone(),
            2,
        ));
        let old = ConfigView::new(
            3,
            json!({"format_on_edit":true}),
            Default::default(),
            vec![],
            ConfigStatus::Active,
        );
        let tier = validate_user(&old.effective).unwrap();
        let session = Arc::new(Session::new(
            Arc::new(Schema::new(sample_schema()).unwrap()),
            crate::subc::test_support::test_ctx(),
            tier,
            old,
            false,
        ));
        session.mark_ready();
        let task = {
            let session = session.clone();
            tokio::spawn(async move { session.run(control, Arc::new(Executor::new())).await })
        };
        let mut changed = json_as::<Value>(golden!("config_changed"));
        changed.as_object_mut().unwrap().remove("project_id");
        assert!(session
            .intercept(&frame(FrameType::Push, 0, changed), &writer, &metrics)
            .await
            .unwrap());
        let (corr, get) = next(&mut written).await;
        assert_eq!(get, json_as::<Value>(golden!("config_get_request")));
        let mut first = json_as::<Value>(golden!("config_get_reply_first_delivery"));
        first["pending"]["effective"] = json!({"format_on_edit":false});
        first["pending"]["sources"] = json!({"/format_on_edit":"user"});
        first["pending"]["layers"] = json!([]);
        first["pending"]["generation"] = json!(4);
        first["pending"]["attempt"] = json!(8);
        assert!(replies.resolve(frame(FrameType::Response, corr, first)));
        let (corr, report) = next(&mut written).await;
        assert_eq!(
            report,
            json_as::<Value>(golden!("config_applied_request_ack"))
        );
        assert_eq!(session.user.snapshot().doc, r#"{"format_on_edit":false}"#);
        assert!(replies.resolve(frame(
            FrameType::Response,
            corr,
            json_as(golden!("config_applied_reply"))
        )));
        task.abort();
        let _ = task.await;
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn settings_changes_apply_after_approval_is_turned_off() {
    tokio::time::timeout(Duration::from_secs(30), async {
        let (writer, mut written) = mpsc::channel(16);
        let replies = readiness::PendingControlReplies::default();
        let metrics = Arc::new(DispatchPathMetrics::new());
        let control = Arc::new(readiness::DaemonControl::new(
            writer.clone(),
            metrics.clone(),
            PROTOCOL_VERSION,
            vec![],
            replies.clone(),
            2,
        ));
        let view = |generation, on_edit: bool, status| {
            ConfigView::new(
                generation,
                json!({"format_on_edit": on_edit}),
                Default::default(),
                vec![],
                status,
            )
        };
        let approved = view(3, true, ConfigStatus::Active);
        let session = Arc::new(Session::new(
            Arc::new(Schema::new(sample_schema()).unwrap()),
            crate::subc::test_support::test_ctx(),
            validate_user(&approved.effective).unwrap(),
            approved,
            false,
        ));
        session.mark_ready();
        let task = {
            let session = session.clone();
            tokio::spawn(async move { session.run(control, Arc::new(Executor::new())).await })
        };
        // The second edit comes while approval is off, the last one after it
        // was turned on again. An approval older than that counts no more.
        for (generation, on_edit, status, expected) in [
            (0, false, ConfigStatus::Unstamped, false),
            (0, true, ConfigStatus::Unstamped, true),
            (5, false, ConfigStatus::Active, false),
            (4, true, ConfigStatus::Active, false),
        ] {
            let mut changed = json_as::<Value>(golden!("config_changed"));
            changed.as_object_mut().unwrap().remove("project_id");
            let push = frame(FrameType::Push, 0, changed);
            assert!(session.intercept(&push, &writer, &metrics).await.unwrap());
            let (corr, get) = next(&mut written).await;
            assert_eq!(get, json_as::<Value>(golden!("config_get_request")));
            let reply = ConfigGetReply::new(Some(view(generation, on_edit, status)), None);
            let reply = serde_json::to_value(reply).unwrap();
            assert!(replies.resolve(frame(FrameType::Response, corr, reply)));
            let expected = json!({"format_on_edit": expected}).to_string();
            let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
            while generation != 4 && session.user.snapshot().doc != expected {
                assert!(
                    tokio::time::Instant::now() < deadline,
                    "{generation} {on_edit}"
                );
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        }
        // The refused answer is behind this one, which the loop asks for after it.
        session.notify_user_changed();
        let _ = next(&mut written).await;
        assert_eq!(session.user.snapshot().doc, r#"{"format_on_edit":false}"#);
        task.abort();
        let _ = task.await;
    })
    .await
    .unwrap();
}

#[test]
fn settings_standalone_observation_still_reads_file_and_project() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().join("project");
    std::fs::create_dir_all(root.join(".cortexkit")).unwrap();
    let file = directory.path().join("aft.jsonc");
    std::fs::write(
        &file,
        "{ // existing JSONC comment\n\"format_on_edit\": false,\n}",
    )
    .unwrap();
    let project = root.join(".cortexkit/aft.jsonc");
    std::fs::write(
        project,
        r#"{"indexes":{"semantic":false},"file_access": {"outside_project": "refuse"}}"#,
    )
    .unwrap();
    let snapshot = crate::subc_config::PreparedBindConfig::read(
        Some(&file),
        &root,
        &crate::harness::Harness::Pi,
    )
    .unwrap();
    assert!(!snapshot.resolved().format_on_edit);
    assert!(!snapshot.resolved().indexes.semantic);
    assert_eq!(
        snapshot.resolved().file_access.outside_project,
        aft_base::config::OutsideProject::AskToChange
    );
    assert!(snapshot.sources(snapshot.resolved()).project.path.is_some());
}

#[test]
fn settings_daemon_never_opens_the_project_file_at_bind() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    // The legacy reader attempts to open this path and refuses the bind.
    std::fs::create_dir_all(root.join(".cortexkit/aft.jsonc")).unwrap();
    let approved = ApprovedUser::new(
        validate_user(&json!({"format_on_edit":true,"bash":{"env":{"EXAMPLE":"daemon"}}})).unwrap(),
    );
    let snapshot = crate::subc_config::PreparedBindConfig::read_with_approved(
        None,
        Some(&approved),
        root,
        &crate::harness::Harness::Pi,
    )
    .unwrap();
    assert!(snapshot.resolved().format_on_edit);
    let bash = &snapshot.resolved().bash;
    assert_eq!(bash.env.get("EXAMPLE").map(String::as_str), Some("daemon"));
    assert!(bash.project_env.is_empty());
    let sources = snapshot.sources(snapshot.resolved());
    assert!(sources.project.path.is_none());
    assert!(sources.user.path.is_none());
}

#[tokio::test]
async fn settings_review_refuses_the_entire_workspace_or_project_snapshot() {
    let schema = Arc::new(Schema::new(crate::config_live::schema::settings_declaration()).unwrap());
    for layer in [ConfigLayer::Workspace, ConfigLayer::Project] {
        let review = |value: Value| {
            let mut user = ConfigLayerSnapshot::file(
                "aft",
                ConfigLayer::User,
                "user/aft.jsonc",
                Some(
                    br#"{"bash":{"env":{"INHERITED":"user setting"},"disclaim_privacy":true}}"#
                        .to_vec(),
                ),
            );
            user.project_id = Some("p".into());
            let mut snapshot = ConfigLayerSnapshot::file(
                "aft",
                layer.clone(),
                "root/.cortexkit/aft.jsonc",
                Some(serde_json::to_vec(&value).unwrap()),
            );
            snapshot.project_id = Some("p".into());
            if layer == ConfigLayer::Workspace {
                snapshot.workspace_id = Some("w".into());
            }
            frame(
                FrameType::Request,
                8,
                json!(ConfigReviewRequest::new(0, vec![user, snapshot], None)),
            )
        };
        let mut cases = vec![
            (
                json!({"format_on_edit":false, "search":{"rerank":{"backend":"onnx"}}}),
                "/search/rerank/backend".to_string(),
            ),
            (
                json!({"bash":{"changed_files":"diff"}}),
                "/bash/changed_files".into(),
            ),
            (
                json!({"harnesses":{"mcp:a/b":{"bash":{"env":{"PATH":"not returned"}}}}}),
                "/harnesses/mcp:a~1b/bash/env/PATH".into(),
            ),
        ];
        for name in [
            "PATH",
            "LD_PRELOAD",
            "LD_LIBRARY_PATH",
            "DYLD_EXAMPLE",
            "BASH_ENV",
            "ENV",
        ] {
            cases.push((
                json!({"bash":{"env":{(name):"not returned"}}}),
                format!("/bash/env/{name}"),
            ));
        }
        for (value, path) in cases {
            let reply = review::response(&schema, &review(value))
                .await
                .unwrap()
                .unwrap();
            let body: ConfigReviewReply = serde_json::from_slice(&reply.body).unwrap();
            assert!(body.fields.is_empty());
            assert_eq!(body.refusals.len(), 1);
            assert_eq!(body.refusals[0].paths, [path]);
            assert_eq!(body.refusals[0].project_id.as_deref(), Some("p"));
            assert!(!String::from_utf8_lossy(&reply.body).contains("not returned"));
        }
        let clean = review(
            json!({"format_on_edit":false, "search":{"rerank":{"backend":"off"}}, "bash":{"env":{"EXAMPLE":"safe"},"changed_files":"off"}}),
        );
        let reply = review::response(&schema, &clean).await.unwrap().unwrap();
        let body: ConfigReviewReply = serde_json::from_slice(&reply.body).unwrap();
        assert!(body.refusals.is_empty(), "{:?}", body.refusals);
        assert!(body
            .fields
            .iter()
            .all(|field| field.project_id.as_deref() == Some("p")));
        assert!(body
            .fields
            .iter()
            .any(|field| field.path == "/storage/cache_dir"));
        assert!(body
            .fields
            .iter()
            .any(|field| field.path == "/bash/env/EXAMPLE"
                && field.new_source == layer.known_layer().unwrap()));
        let loosening = review(json!({"harnesses":{"pi":{"bash":{"disclaim_privacy":false}}}}));
        let reply = review::response(&schema, &loosening)
            .await
            .unwrap()
            .unwrap();
        let body: ConfigReviewReply = serde_json::from_slice(&reply.body).unwrap();
        assert_eq!(
            body.refusals[0].paths,
            ["/harnesses/pi/bash/disclaim_privacy"]
        );
    }
}

#[tokio::test]
async fn settings_review_refuses_higher_worker_rust_analyzer_limits() {
    let schema = Arc::new(Schema::new(crate::config_live::schema::settings_declaration()).unwrap());
    for layer in [ConfigLayer::Workspace, ConfigLayer::Project] {
        let user = ConfigLayerSnapshot::file(
            "aft",
            ConfigLayer::User,
            "user/aft.jsonc",
            Some(br#"{"lsp":{"max_servers":2,"worker_rust_analyzers":2}}"#.to_vec()),
        );
        for key in ["max_servers", "worker_rust_analyzers"] {
            let mut snapshot = ConfigLayerSnapshot::file(
                "aft",
                layer.clone(),
                "root/.cortexkit/aft.jsonc",
                Some(serde_json::to_vec(&json!({"lsp":{(key):3}})).unwrap()),
            );
            snapshot.project_id = Some("p".into());
            if layer == ConfigLayer::Workspace {
                snapshot.workspace_id = Some("w".into());
            }
            let request = frame(
                FrameType::Request,
                8,
                json!(ConfigReviewRequest::new(
                    0,
                    vec![user.clone(), snapshot],
                    None
                )),
            );
            let reply = review::response(&schema, &request).await.unwrap().unwrap();
            let body: ConfigReviewReply = serde_json::from_slice(&reply.body).unwrap();
            assert!(body.fields.is_empty(), "{layer:?} {key}: {body:?}");
            assert_eq!(body.refusals.len(), 1, "{layer:?} {key}: {body:?}");
            assert_eq!(body.refusals[0].paths, [format!("/lsp/{key}")]);
        }
    }
}

#[tokio::test]
async fn settings_two_routes_share_the_project_view_and_unknown_falls_back() {
    tokio::time::timeout(Duration::from_secs(30), async {
        let (writer, mut written) = mpsc::channel(16);
        let replies = readiness::PendingControlReplies::default();
        let metrics = Arc::new(DispatchPathMetrics::new());
        let control = Arc::new(readiness::DaemonControl::new(writer.clone(), metrics.clone(), PROTOCOL_VERSION, vec![], replies.clone(), 2));
        let executor = Arc::new(Executor::new());
        let user_view = ConfigView::new(3, json!({"format_on_edit":true,"lsp":{"max_servers":6}}), Default::default(), vec![], ConfigStatus::Active);
        let user = validate_user(&user_view.effective).unwrap();
        let schema = Arc::new(Schema::new(crate::config_live::schema::settings_declaration()).unwrap());
        let session = Arc::new(Session::new(schema.clone(), crate::subc::test_support::test_ctx(), user, user_view, true));
        session.mark_ready();
        let projects = &session.projects;
        let first_route = projects.slot("registered", session.user(), &schema);
        let second_route = projects.slot("registered", session.user(), &schema);
        let missing = projects.slot("unregistered", session.user(), &schema);
        let daemon = async {
            for _ in 0..2 {
                let (corr, get) = next(&mut written).await;
                let id = get["project_id"].as_str().unwrap();
                if id == "registered" {
                    let layers = vec![
                        ConfigLayerSnapshot::file("aft", ConfigLayer::User, "user/aft.jsonc", Some(br#"{"bash":{"env":{"A":"user"}}}"#.to_vec())),
                        ConfigLayerSnapshot::file("aft", ConfigLayer::Project, "project/.cortexkit/aft.jsonc", Some(br#"{"bash":{"env":{"B":"project"}}}"#.to_vec())),
                    ];
                    let mut view = ConfigView::new(4, json!({"format_on_edit":false,"harnesses":{"pi":{"revision_reads":false}},"lsp":{"max_servers":2},"bash":{"env":{"A":"user","B":"project"}}}), Default::default(), layers, ConfigStatus::Active);
                    view.project_id = Some(id.into());
                    assert!(replies.resolve(frame(FrameType::Response, corr, json!(ConfigGetReply::new(Some(view), None)))));
                } else {
                    assert_eq!(id, "unregistered");
                    assert!(replies.resolve(frame(FrameType::Error, corr, json!(ErrorBody::new("unknown_project", "project is not registered")))));
                }
            }
        };
        let (first, second, unknown, ()) = tokio::join!(first_route.fetch(&control, &executor, true), second_route.fetch(&control, &executor, true), missing.fetch(&control, &executor, true), daemon);
        for result in [first, second, unknown] { result.unwrap(); }
        assert!(written.try_recv().is_err(), "two routes must not issue two requests for one project");
        assert!(Arc::ptr_eq(&first_route, &second_route));
        let root = tempfile::tempdir().unwrap();
        let harness = crate::harness::Harness::Pi;
        let resolved = |view| crate::subc_config::PreparedBindConfig::read_with_approved(None, Some(view), root.path(), &harness).unwrap();
        assert!(!resolved(&first_route.settings).resolved().format_on_edit);
        assert!(!resolved(&second_route.settings).resolved().revision_reads);
        let bound = resolved(&second_route.settings);
        let bash = &bound.resolved().bash;
        assert_eq!(bash.env["A"], "user");
        assert!(!bash.env.contains_key("B"));
        assert_eq!(bash.project_env["B"], "project");
        assert_eq!(resolved(&first_route.settings).resolved().lsp_max_servers, 2);
        assert_eq!(resolved(&first_route.settings).resolved().lsp_user_max_servers, Some(6));
        assert!(resolved(&missing.settings).resolved().format_on_edit);
        let watch = tokio::spawn({
            let session = session.clone();
            let control = control.clone();
            async move { session.run(control, executor).await }
        });
        let mut change = ConfigChanged::new(5, vec![]);
        change.project_id = Some("registered".into());
        assert!(session.intercept(&frame(FrameType::Push, 0, json!(change)), &writer, &metrics).await.unwrap());
        let (corr, get) = next(&mut written).await;
        assert_eq!(get["project_id"], "registered");
        let layers = vec![ConfigLayerSnapshot::file("aft", ConfigLayer::Project, "project/.cortexkit/aft.jsonc", Some(br#"{"bash":{"env":{"B":"updated"}}}"#.to_vec()))];
        let mut pending = ConfigView::new(5, json!({"format_on_edit":true,"bash":{"env":{"B":"updated"}}}), Default::default(), layers, ConfigStatus::Pending);
        pending.project_id = Some("registered".into());
        pending.attempt = Some(11);
        assert!(replies.resolve(frame(FrameType::Response, corr, json!(ConfigGetReply::new(None, Some(pending))))));
        let (corr, applied) = next(&mut written).await;
        assert_eq!(applied["project_id"], "registered");
        assert_eq!(applied["result"], "ack");
        assert_eq!(resolved(&second_route.settings).resolved().bash.project_env["B"], "updated");
        assert!(!resolved(&missing.settings).resolved().bash.env.contains_key("B"));
        assert!(replies.resolve(frame(FrameType::Response, corr, json!(ConfigAppliedReply::new()))));
        watch.abort();
        let _ = watch.await;
        drop(first_route);
        assert!(projects.existing("registered").is_some());
        drop(second_route);
        assert!(projects.existing("registered").is_none());
    }).await.unwrap();
}

/// A connected session on settings generation 3, with a loaded user view, and
/// the daemon's end of its control channel.
struct LiveSession {
    session: Arc<Session>,
    writer: WriterSender,
    written: mpsc::Receiver<WriterFrame>,
    replies: readiness::PendingControlReplies,
    metrics: Arc<DispatchPathMetrics>,
    project: Option<Arc<Project>>,
    task: tokio::task::JoinHandle<()>,
}

impl LiveSession {
    fn start(project: Option<&str>) -> Self {
        let (writer, written) = mpsc::channel(16);
        let replies = readiness::PendingControlReplies::default();
        let metrics = Arc::new(DispatchPathMetrics::new());
        let control = Arc::new(readiness::DaemonControl::new(
            writer.clone(),
            metrics.clone(),
            PROTOCOL_VERSION,
            vec![],
            replies.clone(),
            2,
        ));
        let view = Self::view(3, "standard", None);
        let schema =
            Arc::new(Schema::new(crate::config_live::schema::settings_declaration()).unwrap());
        let session = Arc::new(Session::new(
            schema.clone(),
            crate::subc::test_support::test_ctx(),
            validate_user(&view.effective).unwrap(),
            view,
            true,
        ));
        session.mark_ready();
        let project = project.map(|id| session.projects.slot(id, session.user(), &schema));
        let task = {
            let session = session.clone();
            tokio::spawn(async move { session.run(control, Arc::new(Executor::new())).await })
        };
        Self {
            session,
            writer,
            written,
            replies,
            metrics,
            project,
            task,
        }
    }

    fn view(generation: u64, head: &str, project: Option<&str>) -> ConfigView {
        let mut view = ConfigView::new(
            generation,
            json!({"sandbox": {"profile": {"head": head}}}),
            Default::default(),
            vec![],
            ConfigStatus::Active,
        );
        view.project_id = project.map(str::to_owned);
        view
    }

    async fn announce(&self, generation: u64) {
        let mut change = ConfigChanged::new(generation, vec![]);
        change.project_id = self.project.as_ref().map(|project| project.id.clone());
        assert!(self
            .session
            .intercept(
                &frame(FrameType::Push, 0, json!(change)),
                &self.writer,
                &self.metrics
            )
            .await
            .unwrap());
    }

    /// The next control request, if one is sent within ten virtual minutes.
    async fn request(&mut self) -> Option<(u64, Value)> {
        tokio::time::timeout(Duration::from_secs(600), next(&mut self.written))
            .await
            .ok()
    }

    async fn get(&mut self) -> u64 {
        let (corr, body) = self.request().await.expect("the change is fetched");
        assert_eq!(body["op"], "config.get");
        corr
    }

    fn reply(&self, corr: u64, ty: FrameType, body: Value) {
        assert!(self.replies.resolve(frame(ty, corr, body)));
    }

    fn head_sandbox(&self) -> crate::config::SandboxMode {
        let settings = self
            .project
            .as_ref()
            .map_or(self.session.user(), |project| &project.settings);
        crate::config_resolve::resolve_config(&[settings.snapshot()])
            .config
            .sandbox
            .profile
            .head
    }

    async fn stop(self) {
        self.task.abort();
        let _ = self.task.await;
    }
}

#[tokio::test]
async fn settings_refresh_tracks_changes_to_approved_names_and_their_removal() {
    use super::approved_names::tests::{row, schema, view};

    let mut live = LiveSession::start(None);
    let schema = schema();
    for (generation, old, expected) in [
        (4, Some(false), false),
        (5, Some(true), true),
        (6, None, true),
    ] {
        live.announce(generation).await;
        let corr = live.get().await;
        let mut next = view(&schema, generation, json!({}));
        next.status = ConfigStatus::Pending;
        next.attempt = Some(generation);
        if let Some(value) = old {
            next.left_out = vec![row("/semantic_search", json!(value))];
        }
        live.reply(
            corr,
            FrameType::Response,
            json!(ConfigGetReply::new(None, Some(next))),
        );
        let (corr, applied) = live.request().await.expect("application result");
        assert_eq!(applied["op"], "config.applied");
        assert_eq!(applied["result"], "ack", "{applied}");
        live.reply(
            corr,
            FrameType::Response,
            json_as(golden!("config_applied_reply")),
        );
        let user = live.session.user().user_snapshot();
        assert_eq!(
            resolve_daemon_user_tier(&user).config.indexes.semantic,
            expected
        );
        let mut health = subc_protocol::session::HealthReport::ok();
        note_health(&mut health, Some(&live.session));
        assert_eq!(
            health
                .detail
                .unwrap_or_default()
                .contains("semantic_search"),
            old.is_some()
        );
    }
    live.stop().await;
}

async fn assert_lost_reply_is_fetched_again(project: Option<&str>) {
    use crate::config::SandboxMode;
    let mut live = LiveSession::start(project);
    live.announce(4).await;
    // The daemon announces generation 4 once and never answers these two.
    live.get().await;
    let lost = tokio::time::Instant::now();
    live.get().await;
    assert!(lost.elapsed() <= CONFIG_TIMEOUT + FETCH_RETRY_MIN * 2);
    let corr = live.get().await;
    assert_ne!(live.head_sandbox(), SandboxMode::Strict);
    live.reply(
        corr,
        FrameType::Response,
        json!(ConfigGetReply::new(
            Some(LiveSession::view(4, "strict", project)),
            None
        )),
    );
    assert_eq!(live.request().await, None, "an answered change is settled");
    assert_eq!(live.head_sandbox(), SandboxMode::Strict);
    live.stop().await;
}

#[tokio::test(start_paused = true)]
async fn settings_user_change_is_fetched_again_after_lost_replies() {
    assert_lost_reply_is_fetched_again(None).await;
}

#[tokio::test(start_paused = true)]
async fn settings_project_change_is_fetched_again_after_lost_replies() {
    assert_lost_reply_is_fetched_again(Some("registered")).await;
}

#[tokio::test(start_paused = true)]
async fn settings_new_announcement_does_not_wait_out_the_fetch_backoff() {
    let mut live = LiveSession::start(None);
    live.announce(4).await;
    // Lose replies until the wait between fetches is well over a second.
    for _ in 0..5 {
        live.get().await;
    }
    tokio::time::sleep(CONFIG_TIMEOUT + Duration::from_secs(1)).await;
    let announced = tokio::time::Instant::now();
    live.announce(5).await;
    live.get().await;
    assert!(announced.elapsed() < Duration::from_secs(1));
    live.stop().await;
}

#[tokio::test(start_paused = true)]
async fn settings_refused_fetch_waits_for_the_next_announcement() {
    for project in [None, Some("registered")] {
        let mut live = LiveSession::start(project);
        live.announce(4).await;
        let corr = live.get().await;
        live.reply(
            corr,
            FrameType::Error,
            json!(ErrorBody::new("config_gated", "not approved")),
        );
        assert_eq!(live.request().await, None, "a refusal is an answer");
        live.announce(5).await;
        live.get().await;
        live.stop().await;
    }
}

#[tokio::test(start_paused = true)]
async fn settings_late_approval_refused_by_the_daemon_is_not_fetched_again() {
    let mut live = LiveSession::start(None);
    live.announce(4).await;
    live.get().await;
    let corr = live.get().await;
    let mut pending = LiveSession::view(4, "strict", None);
    pending.status = ConfigStatus::Pending;
    pending.attempt = Some(8);
    live.reply(
        corr,
        FrameType::Response,
        json!(ConfigGetReply::new(None, Some(pending))),
    );
    let (corr, applied) = live.request().await.expect("the view is acknowledged");
    assert_eq!(applied["op"], "config.applied");
    live.reply(
        corr,
        FrameType::Error,
        json!(ErrorBody::new("attempt_expired", "answered too late")),
    );
    assert_eq!(live.request().await, None);
    live.stop().await;
}
