use super::*;

fn dispatch(request: RawRequest, ctx: &AppContext) -> Response {
    match request.command.as_str() {
        "move_file" => aft_tools::commands::move_file::handle_move_file(&request, ctx),
        "delete_file" => aft_tools::commands::delete_file::handle_delete_file(&request, ctx),
        _ => scope_dispatch(request, ctx),
    }
}

#[tokio::test]
async fn outside_setting_distinguishes_file_operations_and_caller_authority() {
    let _lock = CONSENT_TEST_LOCK.lock().await;
    let f = unstored_head();
    f.ctx.update_config(|config| config.disabled_tools.clear());
    set_hold_budget_for_test(Some(Duration::from_millis(300)));

    let mut flow = identity(&f.head_root, Some(stamp("matrix-flow", "head", None)));
    let data = Arc::get_mut(&mut flow.0).unwrap();
    data.scope.as_mut().unwrap().attributes.flow_id = Some("flow".into());
    let AuthenticatedPrincipal::RouteBind { principal_id, .. } = &mut data.spawn_principal else {
        panic!("the fixture binds a route")
    };
    *principal_id = Some("reserved:plexus".into());
    let mut untrusted = identity(
        &f.worker.project_root,
        Some(stamp("matrix-untrusted", "head", None)),
    );
    Arc::get_mut(&mut untrusted.0).unwrap().trust = BindTrust::Untrusted;

    set_outside(
        &f,
        aft_base::config::Config::default()
            .file_access
            .outside_project,
    );
    let initial = f
        .read(&f.head, &f.dir.path().join("elsewhere.txt"), 1)
        .await;
    assert!(text(&initial).contains("unheld contents"), "{initial}");
    assert!(cards(&f).is_empty());

    let mut corr = 100;
    for (setting, head_reads, head_changes, worker_asks) in [
        (OutsideProject::Allow, true, true, true),
        (OutsideProject::AskToChange, true, false, true),
        (OutsideProject::Ask, false, false, true),
        (OutsideProject::Refuse, false, false, false),
    ] {
        set_outside(&f, setting);
        for (role, route) in [
            ("head", &f.head),
            ("worker", &f.worker),
            ("flow", &flow),
            ("untrusted", &untrusted),
        ] {
            let folder = f.dir.path().join(format!("matrix-{setting:?}-{role}"));
            std::fs::create_dir(&folder).unwrap();
            let readable = folder.join("readable.txt");
            let writable = folder.join("write.txt");
            let deletable = folder.join("delete.txt");
            let destination = folder.join("moved.txt");
            for path in [&readable, &deletable] {
                std::fs::write(path, "matrix marker\n").unwrap();
            }
            let source = route.project_root.join("matrix-source.txt");
            std::fs::write(&source, "move marker").unwrap();
            for (tool, args, is_read) in [
                ("read", json!({"path": readable}), true),
                (
                    "grep",
                    json!({"path": folder, "pattern": "matrix marker"}),
                    true,
                ),
                (
                    "write",
                    json!({"path": writable, "content": "written"}),
                    false,
                ),
                (
                    "move",
                    json!({"path": source, "destination": destination}),
                    false,
                ),
                ("delete", json!({"files": [deletable]}), false),
            ] {
                corr += 1;
                let before = cards(&f).len();
                let reply = f.checkout_tool(route, tool, args, corr, dispatch).await;
                let context = format!("{setting:?} {role} {tool}: {reply}");
                let allowed = role == "head" && if is_read { head_reads } else { head_changes };
                let asks = !allowed && worker_asks && matches!(role, "head" | "worker");
                if allowed {
                    assert_ne!(reply["isError"], true, "{context}");
                    if is_read {
                        assert!(text(&reply).contains("matrix marker"), "{context}");
                    }
                } else if asks {
                    assert_eq!(code(&reply), "access_pending", "{context}");
                } else if role == "untrusted" {
                    // This route omits the structured refusal code from its reply.
                    assert_eq!(reply["isError"], true, "{context}");
                    assert!(
                        text(&reply).contains("outside the project root"),
                        "{context}"
                    );
                } else {
                    assert_eq!(refusal(&reply), "path_outside_root", "{context}");
                }
                assert_eq!(cards(&f).len() - before, usize::from(asks), "{context}");
            }
            let changed = role == "head" && head_changes;
            assert_eq!(writable.exists(), changed);
            assert_eq!(destination.exists(), changed);
            assert_eq!(deletable.exists(), !changed);
        }
    }
}

#[tokio::test]
async fn outside_setting_keeps_protected_files_closed() {
    let _lock = CONSENT_TEST_LOCK.lock().await;
    let f = unstored_head();
    set_outside(&f, OutsideProject::AskToChange);
    let denied = f.dir.path().join("denied.txt");
    let storage_file = f.ctx.storage_dir().join("private.txt");
    let gh_config = f.dir.path().join("test-gh");
    std::fs::create_dir(&gh_config).unwrap();
    let login = gh_config.join("hosts.yml");
    for path in [&denied, &storage_file, &login] {
        std::fs::write(path, "closed marker").unwrap();
    }
    f.ctx.update_config(|config| {
        config.sandbox.read_deny.push(denied.clone());
        config.bash.env.insert(
            "GH_CONFIG_DIR".into(),
            gh_config.to_string_lossy().into_owned(),
        );
    });
    for (index, path) in [denied, storage_file, login].iter().enumerate() {
        let reply = f.read(&f.head, path, index as u64 + 1).await;
        assert_eq!(refusal(&reply), "denied_floor", "{path:?}: {reply}");
        assert!(!text(&reply).contains("closed marker"), "{reply}");
    }
    assert!(cards(&f).is_empty());
}

#[tokio::test]
async fn outside_setting_change_does_not_discard_an_open_read_cards_answer() {
    let _lock = CONSENT_TEST_LOCK.lock().await;
    let f = unstored_head();
    set_hold_budget_for_test(Some(Duration::from_secs(5)));
    for (index, outcome) in ["allow_once", "deny"].into_iter().enumerate() {
        set_outside(&f, OutsideProject::Ask);
        let target = f.dir.path().join(format!("open-{index}.txt"));
        std::fs::write(&target, "original request").unwrap();
        let first = f.send_read(&f.head, &target, index as u64 + 1).await;
        wait_for(|| cards(&f).len() > index).await;
        set_outside(&f, OutsideProject::AskToChange);
        let request = &cards(&f)[index];
        f.fake.answer(
            request["call_key"].as_str().unwrap(),
            json!({"state":"settled", "outcome":outcome, "answered_by":"user"}),
        );
        let reply = receive_tool_reply(first).await;
        if outcome == "deny" {
            assert_eq!(code(&reply), "access_declined", "{reply}");
        } else {
            assert!(text(&reply).contains("original request"), "{reply}");
        }
    }
    assert!(f.fake.calls("consent.withdraw").is_empty());
}
