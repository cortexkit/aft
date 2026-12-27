//! Root confinement for a reader that is not a worker, and what `zoom` and
//! `search` may answer inside the fence.

use super::*;

/// A session as a module opens one to read for itself: its own scope, which
/// is no worker's and no head's, and its own principal.
fn module_route(root: &Path, epoch: u64, kind: &str) -> RouteIdentity {
    let mut route = identity(root, "nightly-review", epoch, true);
    let data = Arc::get_mut(&mut route.0).unwrap();
    data.scope = Some(
        serde_json::from_value(json!({
            "owner": {"kind": "reserved", "module_id": "magic-context"},
            "ref": "project-review", "scope_epoch": epoch, "kind": kind,
            "workdir": root, "owner_authorized": true,
        }))
        .unwrap(),
    );
    let AuthenticatedPrincipal::RouteBind { principal_id, .. } = &mut data.spawn_principal else {
        unreachable!()
    };
    *principal_id = Some("reserved:magic-context".into());
    route
}

fn confine_reader() -> Value {
    json!({"op":"tool.catalog", "preset":"reader", "params":{"confine":"root"}})
}

/// The confined fixture, reached through a module's own reader session.
fn reader_fixture() -> Fixture {
    let mut f = Fixture::new();
    f.route = module_route(&f.pin, 7, "ephemeral");
    catalog(confine_reader(), &f.route, &f.ctx).unwrap();
    f
}

fn tool_names(catalog: &Value) -> Vec<String> {
    catalog["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|tool| tool["name"].as_str().unwrap().to_owned())
        .collect()
}

#[test]
fn confined_reader_catalog_golden_vectors() {
    let f = reader_fixture();
    vector(&f, "catalog-reader-request", confine_reader());
    vector(
        &f,
        "catalog-reader-reply",
        catalog(confine_reader(), &f.route, &f.ctx).unwrap(),
    );
    assert!(tool_provider::describe()["capabilities"]
        .as_array()
        .unwrap()
        .contains(&json!("tool-catalog-confine-reader/v1")));
}

#[test]
fn confined_module_reader_keeps_its_fence() {
    let f = Fixture::new();
    let route = module_route(&f.pin, 7, "ephemeral");
    assert!(!confined(&f.ctx, &route).unwrap());
    catalog(json!({"preset":"reader"}), &route, &f.ctx).unwrap();
    assert!(!confined(&f.ctx, &route).unwrap());
    let offered = tool_names(&catalog(confine_reader(), &route, &f.ctx).unwrap());
    assert_eq!(
        offered,
        ["read", "grep", "glob", "search", "outline", "zoom"]
    );

    // A later fetch, a new epoch and another claimed preset keep the fence.
    let next = module_route(&f.pin, 8, "ephemeral");
    for route in [&route, &next] {
        for (preset, count) in [("reader", 6), ("worker", 4), ("head", 4)] {
            let answer = catalog(json!({"preset":preset}), route, &f.ctx).unwrap();
            assert_eq!(tool_names(&answer).len(), count, "{preset}");
            assert!(confined(&f.ctx, route).unwrap());
        }
        for name in TOOLS {
            assert_eq!(
                call(&f.ctx, route, name, arguments(name, "../live/sentinel.rs")).data["code"],
                "path_outside_confined_root",
                "{name}"
            );
        }
        assert_eq!(
            call(&f.ctx, route, "bash", json!({})).data["code"],
            "tool_not_offered_confined"
        );
    }

    // So does a restart, and a program the session runs in code mode.
    let restarted = context(&f.pin, f.storage.path(), None);
    assert!(confined(&restarted, &route).unwrap());
    let mut program = module_route(&f.pin, 7, "ephemeral");
    let data = Arc::get_mut(&mut program.0).unwrap();
    data.scope.as_mut().unwrap().scope_ref = "program".into();
    assert!(!confined(&restarted, &program).unwrap());
    let run_principal = program.spawn_principal.clone();
    Arc::get_mut(&mut program.0).unwrap().run_owner = Some(Arc::new(codemode::RunOwner {
        kind: codemode::RunKind::Agent {
            agent_id: "reviewer".into(),
        },
        run_id: "run".into(),
        task_identity: None,
        owner_route: route.clone(),
        owner_route_channel: None,
        run_route: crate::subc::route_key(5, 1),
        run_principal,
    }));
    assert!(confined(&restarted, &program).unwrap());
}

#[test]
fn confine_for_a_reader_needs_its_own_authenticated_scope() {
    let f = Fixture::new();
    let mut anonymous = module_route(&f.pin, 7, "ephemeral");
    let data = Arc::get_mut(&mut anonymous.0).unwrap();
    let AuthenticatedPrincipal::RouteBind { principal_id, .. } = &mut data.spawn_principal else {
        unreachable!()
    };
    *principal_id = None;
    for (label, route) in [
        ("head scope", module_route(&f.pin, 7, "head")),
        ("no scope", identity(&f.pin, "unscoped", 7, false)),
        ("no principal", anonymous),
    ] {
        assert_eq!(
            catalog(confine_reader(), &route, &f.ctx).unwrap_err().code,
            "confine_requires_scoped_worker",
            "{label}"
        );
    }
    assert_eq!(
        catalog(
            json!({"preset":"reader", "params":{"confine":"none"}}),
            &module_route(&f.pin, 7, "ephemeral"),
            &f.ctx
        )
        .unwrap_err()
        .code,
        "invalid_confine"
    );
    // While aft.db opens, neither the fetch nor a call is answered unconfined.
    let opening = context_without_database(&f.pin, f.storage.path());
    opening.mark_database_runtime_initializing_for_test();
    let route = module_route(&f.pin, 7, "ephemeral");
    assert_eq!(
        catalog(confine_reader(), &route, &opening)
            .unwrap_err()
            .code,
        "confine_policy_unavailable"
    );
    assert!(confined(&opening, &route).is_err());
}

#[test]
fn confined_zoom_answers_each_batch_entry_on_its_own() {
    let f = denied_tree();
    let watch = crate::bounded_io::tests::watch_opens(&f.pin.join("secret.rs"));
    for refused in [
        "../live/sentinel.rs",
        "escape-file",
        "secret.rs",
        "https://example.invalid/private",
        "issue://1",
        r"\\server\share\file.rs",
    ] {
        let batch = json!([
            {"target": refused, "symbols": "outside_secret"},
            {"target": "only.rs", "symbols": "pinned_token"},
        ]);
        // Hosts also send the batch as a string, and the older `targets`.
        for args in [
            json!({"batch": batch, "callgraph": true}),
            json!({"batch": batch.to_string()}),
            json!({"targets": batch}),
        ] {
            let response = f.call("zoom", args);
            assert!(response.success, "{refused}: {response:?}");
            let entries = response.data["targets"].as_array().unwrap();
            let code = entries[0]["response"]["code"].as_str().unwrap();
            if refused == "secret.rs" {
                assert_eq!(entries[0]["response"]["success"], false, "{code}");
            } else {
                assert_eq!(code, "path_outside_confined_root", "{refused}");
            }
            assert_eq!(entries[1]["response"]["success"], true, "{response:?}");
            let text = serde_json::to_string(&response).unwrap();
            assert!(text.contains("fn pinned_token"), "{text}");
            for forbidden in ["fn outside_secret", "denied_bytes", "live/sentinel.rs\""] {
                assert!(
                    !text.contains(forbidden) || refused.contains("sentinel"),
                    "{refused} {forbidden}: {text}"
                );
            }
        }
    }
    assert_eq!(watch.opens.load(std::sync::atomic::Ordering::Relaxed), 0);
}

#[test]
fn confined_zoom_checks_every_form_of_a_target() {
    let f = Fixture::new();
    let outside = "../live/sentinel.rs";
    for args in [
        json!({"path": outside, "symbols": "outside_secret"}),
        json!({"filePath": outside, "symbol": "outside_secret"}),
        json!({"url": "https://example.invalid/", "symbols": "Overview"}),
        json!({" target ": outside, "symbols": "outside_secret"}),
        json!({"targets": [{"filePath": outside, "symbol": "outside_secret"}]}),
        json!({"batch": [{" path ": outside, "symbols": "outside_secret"}]}),
        json!({"batch": format!("[{{\"target\":{outside:?},\"symbols\":\"outside_secret\"}}]")}),
    ] {
        let response = f.call("zoom", args.clone());
        assert_eq!(
            response.data["code"], "path_outside_confined_root",
            "{args}: {response:?}"
        );
        assert!(!serde_json::to_string(&response)
            .unwrap()
            .contains("fn outside_secret"));
    }
}

/// A module that re-exports from another file is followed only to files the
/// call may read, and an outside `tsconfig.json` resolves nothing.
#[test]
fn confined_zoom_does_not_follow_a_re_export_out_of_the_fence() {
    let f = Fixture::new();
    let write = |path: PathBuf, text: &str| std::fs::write(path, text).unwrap();
    write(
        f.live.join("out.ts"),
        "export function outsideThing() { return hiddenBody(); }\n",
    );
    write(
        f.pin.join("closed.ts"),
        "export function closedThing() { return hiddenBody(); }\n",
    );
    write(
        f.pin.join("inner.ts"),
        "export function innerThing() { return visibleBody(); }\n",
    );
    write(
        f.repo.path().join("tsconfig.json"),
        r#"{"compilerOptions":{"baseUrl":".","paths":{"@outside":["pin/inner.ts"]}}}"#,
    );
    for (name, source) in [
        ("parent", "export { outsideThing } from \"../live/out\";\n"),
        ("link", "export * from \"./escape/out\";\n"),
        ("closed", "export * from \"./closed\";\n"),
        ("config", "export * from \"@outside\";\n"),
        ("inside", "export { innerThing } from \"./inner\";\n"),
    ] {
        write(f.pin.join(format!("index-{name}.ts")), source);
    }
    f.ctx
        .update_config(|config| config.sandbox.read_deny = vec![f.pin.join("closed.ts")]);
    let watches = [f.live.join("out.ts"), f.pin.join("closed.ts")]
        .map(|path| crate::bounded_io::tests::watch_opens(&path));
    let zoom = |name: &str, symbol: &str| {
        f.call(
            "zoom",
            json!({"batch":[{"target":format!("index-{name}.ts"), "symbols":symbol}], "callgraph":true}),
        )
    };
    for (name, symbol) in [
        ("parent", "outsideThing"),
        ("link", "outsideThing"),
        ("closed", "closedThing"),
        ("config", "innerThing"),
    ] {
        let response = zoom(name, symbol);
        let text = serde_json::to_string(&response).unwrap();
        assert_eq!(
            response.data["targets"][0]["response"]["code"], "symbol_not_found",
            "{name}: {text}"
        );
        for forbidden in ["Body", "live", "/closed.ts"] {
            assert!(!text.contains(forbidden), "{name} {forbidden}: {text}");
        }
    }
    for watch in &watches {
        assert_eq!(watch.opens.load(std::sync::atomic::Ordering::Relaxed), 0);
    }
    assert!(serde_json::to_string(&zoom("inside", "innerThing"))
        .unwrap()
        .contains("visibleBody"));
}

/// The denied tree with its search indexes published, plus a name each kind
/// of forbidden file defines.
fn indexed_tree() -> Fixture {
    let f = denied_tree();
    std::fs::write(f.pin.join("vault/deep.rs"), "fn vault_only_name() {}\n").unwrap();
    std::fs::write(f.live.join("moved.rs"), "fn moved_outside_name() {}\n").unwrap();
    std::fs::write(f.pin.join("moving.rs"), "fn moved_outside_name() {}\n").unwrap();
    std::fs::write(
        f.pin.join("open/caller.rs"),
        "fn open_caller() { pinned_token(); }\n",
    )
    .unwrap();
    f.ctx.update_config(|config| {
        config.indexes.trigram = true;
        config.indexes.callgraph = true;
        config.indexes.semantic = false;
    });
    f.ctx.set_canonical_cache_root(f.pin.clone());
    aft_engine::test_bridge::display_data::surfaces::bind_for_test(&f.ctx);
    f
}

fn searches() -> Vec<Value> {
    vec![
        json!({"query":"pinned_token"}),
        json!({"pattern":"fn \\w+"}),
        json!({"query":"where is the pinned token made", "pattern":"pinned_token"}),
        json!({"query":"secret.rs"}),
        json!({"query":"vault_only_name"}),
        json!({"query":"vault_only_nam"}),
        json!({"query":"moved_outside_name"}),
        json!({"query":"moved_outside_nam"}),
        json!({"query":"\"denied_bytes\""}),
        json!({"query":"outside_secret"}),
        json!({"pattern":"pinned_token", "path":"."}),
        json!({"query":"pinned_token", "path":"open"}),
        json!({"query":"pinned_token", "include":"../live/*"}),
    ]
}

/// The words of `args` can come back in the reply; anything else that only a
/// forbidden file holds cannot.
fn assert_inside(args: &Value, response: &Response, forbidden: &[&str]) {
    let asked = args.to_string();
    let native = serde_json::to_string(response).unwrap();
    let text = crate::subc_format::format_response("search", response, false);
    for forbidden in forbidden.iter().filter(|word| !asked.contains(*word)) {
        assert!(!native.contains(forbidden), "{args} {forbidden}: {native}");
        assert!(!text.contains(forbidden), "{args} {forbidden}: {text}");
    }
    for row in response.data["results"].as_array().into_iter().flatten() {
        let file = row["file"].as_str().unwrap();
        let path = std::fs::canonicalize(Path::new(file)).unwrap_or_else(|_| file.into());
        for forbidden in ["secret.rs", "vault", "live", "moving.rs"] {
            assert!(!path.to_string_lossy().contains(forbidden), "{args}: {row}");
        }
    }
}

#[test]
fn confined_search_answers_only_from_readable_files() {
    use std::sync::atomic::Ordering::Relaxed;
    const FORBIDDEN: [&str; 7] = [
        "secret.rs",
        "vault",
        "denied_bytes",
        "vault_only_name",
        "moved_outside_name",
        "moving.rs",
        "sentinel",
    ];
    let f = indexed_tree();
    // An unconfined session of the same project fills the shared memos first.
    let free = identity(&f.pin, "ordinary-worker", 7, true);
    f.ctx
        .update_config(|config| config.sandbox.read_deny.clear());
    let found = call(&f.ctx, &free, "search", json!({"query":"vault_only_name"}));
    assert!(
        found.data.to_string().contains("vault/deep.rs"),
        "{found:?}"
    );
    for args in searches() {
        call(&f.ctx, &free, "search", args);
    }
    f.ctx.update_config(|config| {
        config.sandbox.read_deny = vec![f.pin.join("secret.rs"), f.pin.join("vault")]
    });
    // A file the index still lists became a link that leads out.
    std::fs::remove_file(f.pin.join("moving.rs")).unwrap();
    std::os::unix::fs::symlink("../live/moved.rs", f.pin.join("moving.rs")).unwrap();
    let watches = [
        f.live.join("sentinel.rs"),
        f.live.join("moved.rs"),
        f.pin.join("secret.rs"),
        f.pin.join("vault/deep.rs"),
    ]
    .map(|path| crate::bounded_io::tests::watch_opens(&path));
    let asks = aft_engine::test_bridge::display_data::context::confinement::ask_calls();
    let mut answered = 0;
    for args in searches() {
        let response = f.call("search", args.clone());
        assert_inside(&args, &response, &FORBIDDEN);
        answered += usize::from(response.data["results"].as_array().is_some_and(|rows| {
            rows.iter()
                .any(|row| row["file"].as_str().unwrap().ends_with("kept.rs"))
        }));
    }
    assert!(answered >= 4, "only {answered} searches found kept.rs");
    // A name that only a closed file defines is not offered by zoom either.
    let missing = f.call(
        "zoom",
        json!({"batch":[{"target":"only.rs","symbols":"vault_only_name"}]}),
    );
    assert!(!missing.data.to_string().contains("deep.rs"), "{missing:?}");
    for watch in &watches {
        assert_eq!(watch.opens.load(Relaxed), 0);
    }
    assert_eq!(
        aft_engine::test_bridge::display_data::context::confinement::ask_calls(),
        asks
    );
}

/// Without a usable index, a pattern search walks the folder.
#[test]
fn confined_search_without_an_index_stays_inside() {
    let f = denied_tree();
    std::os::unix::fs::symlink("../live/sentinel.rs", f.pin.join("outside-file.rs")).unwrap();
    let args = json!({"pattern":"outside_secret|pinned_token"});
    let response = f.call("search", args.clone());
    assert!(response.success, "{response:?}");
    assert_inside(
        &args,
        &response,
        &["secret.rs", "vault", "denied_bytes", "outside-file.rs"],
    );
    assert!(
        response.data.to_string().contains("kept.rs"),
        "{response:?}"
    );
}

/// A repository inside the confined root may be searched. The checkout that
/// surrounds the root may not, even when Git would name it as the root of the
/// folder.
#[test]
fn confined_search_of_a_folder_stays_in_the_root() {
    let f = Fixture::new();
    std::fs::create_dir(f.pin.join("folder")).unwrap();
    std::fs::write(f.pin.join("folder/part.rs"), "fn pinned_token() {}\n").unwrap();
    let nested = f.pin.join("nested");
    std::fs::create_dir(&nested).unwrap();
    std::fs::write(nested.join("child.rs"), "fn pinned_token() {}\n").unwrap();
    std::os::unix::fs::symlink("../../live", nested.join("out")).unwrap();
    assert!(crate::git_test_support::git_command()
        .args(["init", "-q"])
        .current_dir(&nested)
        .status()
        .unwrap()
        .success());
    for (path, expected) in [("folder", "part.rs"), ("nested", "child.rs")] {
        let args = json!({"pattern":"outside_secret|pinned_token", "path":path});
        let response = f.call("search", args.clone());
        assert!(response.success, "{path}: {response:?}");
        let text = response.data.to_string();
        assert!(text.contains(expected), "{path}: {text}");
        for forbidden in ["only.rs", "sentinel"] {
            assert!(!text.contains(forbidden), "{path}: {text}");
        }
    }
    let response = f.call("search", arguments("search", "nested/out"));
    assert_eq!(response.data["code"], "path_outside_confined_root");
}

/// The whole text of the reader's own cut tool result lies outside its root.
/// `read` and `grep` open that one file, and the fence stays as it was for
/// everything else.
#[test]
fn a_confined_reader_opens_only_its_own_saved_outputs() {
    use cortexkit_role_llm_runner::saved_output;

    let f = reader_fixture();
    let temp = tempfile::tempdir().unwrap();
    let data = temp.path().canonicalize().unwrap();
    aft_base::cortexkit_data::test_data_folders::add(data.clone());
    let save = |session: &str| {
        let route = f.route.saved_output_route().unwrap();
        let folder = saved_output::folder(&data, "runner-a", &route.harness, session).unwrap();
        std::fs::create_dir_all(&folder).unwrap();
        let file = folder.join(saved_output::file_name("call-1"));
        std::fs::write(&file, "first line\npinned_token kept\nlast line\n").unwrap();
        file
    };
    let own = save(&f.route.session);
    let other = save("another-session");
    let text = |response: &Response| serde_json::to_string(response).unwrap();
    let ranged = |path: &Path| json!({"path": path, "startLine": 2, "endLine": 2});
    let search = |path: &Path| json!({"pattern": "pinned_token", "path": path});

    // Without the session's own route the fence closes the file too.
    assert_eq!(
        f.call("read", ranged(&own)).data["code"],
        "path_outside_confined_root"
    );

    let _route = crate::saved_outputs::enter(f.route.saved_output_route());
    let read = f.call("read", ranged(&own));
    assert!(read.success, "{read:?}");
    assert!(text(&read).contains("pinned_token kept") && !text(&read).contains("first line"));
    // A session that began with an older catalog names the argument this way.
    let read = f.call("read", arguments("read", &own.display().to_string()));
    assert!(text(&read).contains("pinned_token kept"), "{read:?}");
    let found = f.call("grep", search(&own));
    assert!(found.success, "{found:?}");
    assert!(text(&found).contains("pinned_token kept"));

    for response in [
        f.call("read", ranged(&other)),
        f.call("grep", search(&other)),
    ] {
        assert_eq!(
            response.data["message"],
            crate::saved_outputs::OTHER_SESSION,
            "{response:?}"
        );
    }
    let folder = own.parent().unwrap().display().to_string();
    for name in TOOLS {
        let mut inputs = vec![folder.clone(), data.display().to_string()];
        if !matches!(name, "read" | "grep") {
            inputs.push(own.display().to_string());
        }
        for input in inputs {
            let response = f.call(name, arguments(name, &input));
            assert!(!response.success, "{name} {input}: {response:?}");
            assert!(!text(&response).contains("pinned_token kept"));
        }
    }
    std::fs::remove_file(&own).unwrap();
    assert_eq!(
        f.call("read", ranged(&own)).data["message"],
        crate::saved_outputs::GONE
    );
}

/// The same session's route, opened by another caller and trusted as in a real
/// bind.
fn opened_by(root: &Path, module: &str, harness: &str) -> RouteIdentity {
    let mut route = module_route(root, 7, "ephemeral");
    let data = Arc::get_mut(&mut route.0).unwrap();
    let AuthenticatedPrincipal::RouteBind { principal_id, .. } = &mut data.spawn_principal else {
        unreachable!()
    };
    *principal_id = Some(format!("reserved:{module}"));
    data.harness = harness.parse().unwrap();
    data.trust = trust_for_bind(
        harness,
        &Some(subc_protocol::Principal::Reserved {
            module_id: module.into(),
        }),
    );
    route
}

/// The context manager plans the tools of its nightly review and Model Runner
/// runs it. The runner refuses a plan whose tools carry other tags than its own
/// catalog has.
#[test]
fn a_module_that_plans_a_run_sees_the_same_tools_as_the_runner() {
    let f = reader_fixture();
    let planner = opened_by(&f.pin, "magic-context", "runner");
    let runner = opened_by(&f.pin, "llm-runner", "runner");
    assert_eq!(planner.trust, BindTrust::Untrusted);
    assert_eq!(runner.trust, BindTrust::FirstParty);
    for request in [
        confine_reader(),
        json!({"op":"tool.catalog", "preset":"reader"}),
    ] {
        let tools = |route| catalog(request.clone(), route, &f.ctx).unwrap()["tools"].clone();
        assert_eq!(tools(&planner), tools(&runner), "{request}");
    }
}

#[test]
fn a_confined_catalog_marks_the_tools_that_open_saved_outputs() {
    let f = reader_fixture();
    let marked = |route: &RouteIdentity| {
        catalog(confine_reader(), route, &f.ctx).unwrap()["tools"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|tool| {
                tool["capabilities"]
                    .as_array()
                    .is_some_and(|tags| tags.contains(&json!("output.read/v1")))
            })
            .map(|tool| tool["name"].as_str().unwrap().to_owned())
            .collect::<Vec<_>>()
    };
    assert_eq!(marked(&f.route), ["read", "grep"]);
    let by = |module, harness| {
        let route = opened_by(&f.pin, module, harness);
        let request = json!({"op":"tool.catalog", "preset":"reader"});
        catalog(request, &route, &f.ctx).unwrap()["tools"]
            .to_string()
            .contains("output.read/v1")
    };
    assert!(by("magic-context", "runner"));
    // Their files lie elsewhere, or they only look at a session.
    for (module, harness) in [
        ("subc-mcp", "mcp:some-client"),
        ("callosum", "runner"),
        ("occipital", "runner"),
    ] {
        assert!(!by(module, harness), "{module}");
    }
}
