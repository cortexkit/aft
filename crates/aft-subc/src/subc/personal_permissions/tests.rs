use super::*;

#[test]
fn personal_outside_setting_by_tool_and_host() {
    use crate::access_policy::{
        capture_outside_route_policy, AccessDecision, AccessDenial, AccessPolicy, AskRoute,
    };
    use crate::config::{Config, OutsideProject};

    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("project");
    std::fs::create_dir(&root).unwrap();
    let root_id = ProjectRootId::from_path(&root).unwrap();
    let mut config = Config {
        project_root: Some(root.clone()),
        ..Config::default()
    };
    let calls = [
        ("read", json!({}), true),
        ("grep", json!({}), true),
        ("glob", json!({}), true),
        ("search", json!({}), true),
        ("outline", json!({}), true),
        ("zoom", json!({}), true),
        ("callgraph", json!({}), true),
        ("inspect", json!({}), true),
        ("write", json!({}), false),
        ("edit", json!({}), false),
        ("patch", json!({}), false), // apply_patch is normalized to patch
        ("move", json!({}), false),
        ("delete", json!({}), false),
        ("safety", json!({"op":"restore"}), false),
        ("bash", json!({}), false),
    ];
    for (setting, free_reads, free_changes) in [
        (OutsideProject::Allow, true, true),
        (OutsideProject::AskToChange, true, false),
        (OutsideProject::Ask, false, false),
        (OutsideProject::Refuse, false, false),
    ] {
        config.file_access.outside_project = setting;
        let ctx = AppContext::from_app(crate::test_app(), config.clone());
        for harness in ["opencode", "pi"] {
            let mut identity = super::super::route_test_fixtures::route_identity_with_trust(
                &root_id,
                "personal-outside-matrix",
                BindTrust::FirstParty,
            );
            Arc::get_mut(&mut identity.0).unwrap().harness = harness.into();
            let identity = identity.with_personal_permissions(true);
            for (name, args, reads_only) in &calls {
                let context = format!("{setting:?} {harness} {name}");
                let free = if *reads_only {
                    free_reads
                } else {
                    free_changes
                };
                assert_eq!(
                    outside_rules_only(&ctx, &identity, "matrix", name, args),
                    harness == "opencode" && free,
                    "{context}"
                );
                let route = super::super::call_policy::with_tool_call_policy(
                    &ctx,
                    &identity,
                    "matrix",
                    AskRoute::Elicitation { once: Vec::new() },
                    BindTrust::FirstParty,
                    name,
                    args.clone(),
                    |_| capture_outside_route_policy(),
                    |result| result.ok().expect("personal caller admitted"),
                );
                let policy = AccessPolicy::from_config_for_route(
                    &config,
                    &dir.path().join("data"),
                    vec![root.clone()],
                    dir.path(),
                    route,
                );
                let expected = |allowed| match setting {
                    OutsideProject::Refuse => AccessDecision::Deny(AccessDenial::OutsideRoots),
                    _ if allowed && harness == "pi" => AccessDecision::Allow,
                    _ => AccessDecision::Ask,
                };
                assert_eq!(
                    policy.outside_for_file_operation(AccessOperation::Read),
                    expected(free),
                    "{context}"
                );
                assert_eq!(policy.outside_for_file_call(), expected(free), "{context}");
                assert_eq!(
                    policy.outside_for_file_operation(AccessOperation::Write),
                    expected(free_changes),
                    "{context}"
                );
                assert_eq!(
                    policy.decide_command_target(AccessOperation::Read, &dir.path().join("other")),
                    expected(free_changes),
                    "{context}"
                );
            }
        }
    }
}

fn stamp(kind: &str, owner: &str, agent: Option<&str>, authorized: bool) -> ScopeStamp {
    serde_json::from_value(json!({
        "kind": kind, "ref": "personal-trial", "scope_epoch": 1,
        "owner_authorized": authorized, "owner": {"kind":"reserved", "module_id":owner},
        "attributes": {"agent_id": agent, "personal": true},
    }))
    .unwrap()
}

#[test]
fn personal_trial_requires_every_authenticated_bind_fact() {
    let capability = [CAPABILITY.to_owned()];
    let caps = Some(capability.as_slice());
    // The service lists the harness module among the owners of personal scopes,
    // not among those that `owner_authorized` speaks of.
    for authorized in [false, true] {
        for kind in ["head", "worker"] {
            let own = stamp(kind, "thalamus-harness", None, authorized);
            assert!(for_bind(Some(&own), caps), "{own:?}");
        }
    }
    let own = stamp("head", "thalamus-harness", None, false);
    let child = stamp("worker", "thalamus-harness", None, false);
    let other_capability = ["asks_person/v2".into()];
    assert!(!for_bind(Some(&child), Some(&other_capability)));
    assert!(!for_bind(Some(&child), None));
    for (owner, agent) in [
        ("prefrontal-core", None),
        ("thalamus-harness", Some("agent-1")),
    ] {
        let unproven = stamp("worker", owner, agent, true);
        assert!(marked(Some(&unproven)) && !for_bind(Some(&unproven), caps));
    }
    let mut unknown: Value = serde_json::to_value(&child).unwrap();
    unknown["attributes"]
        .as_object_mut()
        .unwrap()
        .remove("personal");
    unknown["attributes"]["personal_v2"] = json!(true);
    assert!(serde_json::from_value::<ScopeStamp>(unknown).is_err());
    let mut managed = own.clone();
    managed.attributes.personal = None;
    assert!(marked(Some(&own)) && !marked(Some(&managed)) && !marked(None));
    for (scope, caps) in [
        (Some(managed), caps),
        (
            Some(stamp("head", "thalamus-harness", Some("agent-1"), true)),
            caps,
        ),
        (
            Some(stamp("ephemeral", "thalamus-harness", None, true)),
            caps,
        ),
        (Some(stamp("head", "prefrontal-core", None, true)), caps),
        (Some(own), None),
        (None, caps),
    ] {
        assert!(!for_bind(scope.as_ref(), caps), "{scope:?} {caps:?}");
    }
}

#[test]
fn personal_trial_permission_resources_match_host_shapes() {
    let root = Path::new(if cfg!(windows) {
        "C:/project"
    } else {
        "/project"
    });
    let outside = Path::new(if cfg!(windows) {
        "C:/notes/plan.md"
    } else {
        "/notes/plan.md"
    });
    let inside = root.join("src").join("a.ts");
    let inside_pattern = "src/a.ts";
    for (path, diff, permission, pattern, metadata) in [
        (
            inside.as_path(),
            None,
            "read",
            json!(inside_pattern),
            json!({}),
        ),
        (outside, None, "read", json!(outside), json!({})),
        (
            inside.as_path(),
            Some("-before\n+after"),
            "edit",
            json!(inside_pattern),
            json!({"filepath":inside, "diff":"-before\n+after"}),
        ),
        (
            outside,
            Some(""),
            "edit",
            json!(outside),
            json!({"filepath":outside, "diff":""}),
        ),
    ] {
        assert_eq!(
            file_question(root, root, path, path, diff).body(41, Some("call-1"))["params"]["_meta"]
                [META],
            json!({
                "version":1, "in_reply_to":41, "call_key":"call-1", "permission":permission, "patterns":[pattern],
                "always":["*"], "metadata":metadata, "exception":false,
            })
        );
    }
    let grant = AccessGrant {
        path: outside.into(),
        operation: AccessOperation::Read,
        kind: GrantKind::File,
    };
    let body = outside_question(&grant, outside, "opencode", false).body(41, None);
    assert_eq!(
        body["params"]["_meta"][META],
        json!({
            "version":1, "in_reply_to":41, "permission":"external_directory", "patterns":[outside],
            "always":[outside], "metadata":{"filepath":outside,"parentDir":outside.parent()}, "exception":true,
        })
    );
}

#[test]
fn personal_trial_catalog_has_no_implicit_permission_fallback() {
    let manifest = manifest::build_manifest_for_host(true);
    let Some(ProviderRole::ToolProvider { tools, .. }) = manifest.provides.first() else {
        panic!("tool provider")
    };
    for entry in tools {
        assert!(tool(&entry.name).is_some(), "{}", entry.name);
    }
    assert_eq!(tool("bash_watch"), Some(Tool::Companion));
    for edit in [
        json!({"patch":"hashline grammar"}),
        json!({"path":"*.rs","edits":[{"oldString":"x"}]}),
        json!({"path":"a.rs","symbol":"x","content":"y"}),
        json!({"path":"a.rs","edits":[{"startLine":1,"endLine":2,"content":"x"}]}),
    ] {
        assert!(allowed_arguments("edit", &edit), "{edit}");
    }
    assert!(allowed_arguments(
        "edit",
        &json!({"path":"a.rs","edits":[{"oldString":"x","newString":"y"}]})
    ));
    for key in [
        "sudo",
        "runon",
        "escape_sandbox",
        "local_secrets",
        "return_paths",
    ] {
        assert!(!allowed_arguments("bash", &json!({(key): "not offered"})));
    }
}

#[test]
fn personal_trial_argument_question_names_all_delete_paths() {
    let root = Path::new(".");
    let args = json!({"files":["a.txt","b.txt"]});
    let request = RawRequest {
        id: "delete".into(),
        command: "delete_file".into(),
        session_id: None,
        lsp_hints: None,
        params: args.clone(),
    };
    let question = questions::from_arguments("delete", &args, &request, root, root, &[]).unwrap();
    assert_eq!(question.permission, "edit");
    assert_eq!(question.patterns, ["a.txt", "b.txt"]);
    assert_eq!(question.metadata, json!({"action":"delete","count":2}));
}

#[test]
fn personal_trial_only_the_pi_outside_question_can_use_unavailable() {
    let no_screen = serde_json::to_vec(&json!({"result":{"action":"cancel","_meta":{(META):{
        "version":1,"outcome":"unavailable"
    }}}}))
    .unwrap();
    let bad_answer = serde_json::to_vec(
        &json!({"result":{"action":"accept","content":{"decision":"allow"},"_meta":{(META):{
            "version":1,"outcome":"unavailable"
        }}}}),
    )
    .unwrap();
    assert!(!reply_is_allow(&no_screen));
    assert!(outside_reply_is_allow_on_pi(&no_screen));
    assert!(!outside_reply_is_allow_on_pi(&bad_answer));
    let root = Path::new(".");
    let grant = AccessGrant {
        path: root.join("elsewhere"),
        operation: AccessOperation::Read,
        kind: GrantKind::File,
    };
    let outside = outside_question(&grant, &grant.path, "pi", false);
    assert!(outside.allow_without_screen("pi"));
    assert!(!outside.allow_without_screen("opencode"));
    assert!(!file_question(root, root, root, root, None).allow_without_screen("pi"));
    let body = outside.body(41, None);
    assert_eq!(
        body["params"]["_meta"][META]["title"],
        "Allow outside access?"
    );
}

#[test]
fn personal_trial_terminal_text_cannot_look_like_a_shell_command() {
    let request = RawRequest {
        id: "terminal".into(),
        command: "bash_write".into(),
        session_id: None,
        lsp_hints: None,
        params: json!({"task_id":"test-terminal"}),
    };
    let text = json!({"input":["text\u{202e}",{"key":"enter"}]});
    let q = questions::terminal_text("opencode2", &request, &text).unwrap();
    let shape = &q.body(41, None)["params"]["_meta"][META];
    assert_eq!(shape["permission"], "shell");
    assert_eq!(
        shape["patterns"],
        json!(["bash_write test-terminal text\\u{202e}<enter>"])
    );
    assert_eq!(shape["always"], json!(["bash_write test-terminal *"]));
    assert_eq!(shape["about"], "terminal_text");
    assert!(questions::terminal_text("pi", &request, &text).is_none());
    assert!(questions::terminal_text(
        "opencode2",
        &request,
        &json!({"input":["\r",{"key":"ctrl-c"}]})
    )
    .is_none());
}

#[test]
fn personal_trial_bash_questions_keep_opencode_permission_resources() {
    let unreadable = "cat <<'END'\nENDING\r\nEND\ngit stash show; echo after";
    let unknown_cwd = r#"cd "$DEST" && cat checksums"#;
    let reason = "Working directory is unknown; approve this exact command.";
    for (command, scan, expected) in [
        (
            "cat a | grep b | wc -l",
            json!([
                {"kind":"bash","patterns":["cat a"],"always":["cat *"]},
                {"kind":"bash","patterns":["grep b","grep b"],"always":["grep *"]},
                {"kind":"bash","patterns":["wc -l"],"always":["wc *"]},
            ]),
            json!([{"permission":"bash","patterns":["cat a","grep b","wc -l"],
                "always":["cat *","grep *","wc *"],"metadata":{},"exception":false}]),
        ),
        (
            unknown_cwd,
            json!([{"kind":"bash","patterns":[unknown_cwd],"always":[],"reason":reason}]),
            json!([{"permission":"bash","patterns":[unknown_cwd],"always":[],
                "metadata":{"aftReason":reason},"exception":false}]),
        ),
        (
            unreadable,
            json!([{"kind":"bash","patterns":["*"],"always":[],"unreadable":true}]),
            json!([{"permission":"bash","patterns":["*"],"always":[],
                "metadata":{"input":{"command":unreadable}},"exception":true,"about":"unreadable_command"}]),
        ),
    ] {
        let plan = bash::BashElicitationPlan {
            command: command.into(),
            asks: serde_json::from_value(scan).unwrap(),
            grants: Vec::new(),
        };
        let questions = bash_questions(&plan)
            .into_iter()
            .map(|question| {
                let mut host = question.body(41, None)["params"]["_meta"][META].clone();
                let shape = host.as_object_mut().unwrap();
                shape.remove("in_reply_to");
                shape.remove("version");
                host
            })
            .collect::<Vec<_>>();
        assert_eq!(json!(questions), expected, "{command}");
    }
}
