use super::*;

fn stamp(kind: &str, owner: &str, agent: Option<&str>, authorized: bool) -> ScopeStamp {
    serde_json::from_value(json!({
        "kind": kind, "ref": "personal-trial", "scope_epoch": 1,
        "owner_authorized": authorized, "owner": {"kind":"reserved", "module_id":owner},
        "attributes": {"agent_id": agent},
    }))
    .unwrap()
}

#[test]
fn personal_trial_requires_every_authenticated_bind_fact() {
    let capability = [CAPABILITY.to_owned()];
    let caps = Some(capability.as_slice());
    let own = stamp("head", "thalamus-harness", None, true);
    assert_eq!(
        for_bind(Some(&own), "opencode", caps),
        cfg!(feature = "personal-trial")
    );
    for (scope, harness, caps) in [
        (
            Some(stamp("head", "thalamus-harness", Some("agent-1"), true)),
            "opencode",
            caps,
        ),
        (
            Some(stamp("worker", "thalamus-harness", None, true)),
            "opencode",
            caps,
        ),
        (
            Some(stamp("head", "prefrontal-core", None, true)),
            "opencode",
            caps,
        ),
        (
            Some(stamp("head", "thalamus-harness", None, false)),
            "opencode",
            caps,
        ),
        (Some(own.clone()), "opencode", None),
        (Some(own), "pi", caps),
        (None, "opencode", caps),
    ] {
        assert!(
            !for_bind(scope.as_ref(), harness, caps),
            "{scope:?} {harness:?} {caps:?}"
        );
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
    let inside_pattern = Path::new("src").join("a.ts");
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
            file_question(root, path, diff).body(41, Some("call-1"))["params"]["_meta"][META],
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
    let body = outside_question(&grant).body(41, None);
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
        let expected = match entry.name.as_str() {
            "read" => Some(Tool::Read),
            "edit" | "write" => Some(Tool::Edit),
            "bash" => Some(Tool::Bash),
            "conflicts" | "ast_search" => Some(Tool::Observe),
            _ => None,
        };
        assert_eq!(tool(&entry.name), expected, "{}", entry.name);
        if expected.is_none() {
            assert!(
                !allowed_arguments(&entry.name, &json!({})),
                "{}",
                entry.name
            );
        }
    }
    for rejected in [
        json!({"patch":"hashline grammar"}),
        json!({"path":"*.rs","edits":[{"oldString":"x"}]}),
        json!({"path":"a.rs","symbol":"x","content":"y"}),
        json!({"path":"a.rs","edits":[{"startLine":1,"endLine":2,"content":"x"}]}),
    ] {
        assert!(!allowed_arguments("edit", &rejected), "{rejected}");
    }
    assert!(allowed_arguments(
        "edit",
        &json!({"path":"a.rs","edits":[{"oldString":"x","newString":"y"}]})
    ));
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
                "metadata":{"input":{"command":unreadable}},"exception":true}]),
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
