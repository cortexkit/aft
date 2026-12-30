#[cfg(unix)]
#[tokio::test]
async fn consent_scope_outline_settlement_precedes_cleanup_and_zoom_via_symlink() {
    let _lock = CONSENT_TEST_LOCK.lock().await;
    let f = fixture(FakeCingulate::up());
    set_hold_budget_for_test(None);
    let target = f.head_root.join("live.rs");
    std::fs::write(&target, "pub fn retained() -> bool { true }\n").unwrap();
    let alias = f.dir.path().join("target");
    std::os::unix::fs::symlink(&f.head_root, &alias).unwrap();
    let received = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    install_test_transport(Some(Arc::new(ReceiptGate {
        fake: Arc::clone(&f.fake),
        received: Arc::clone(&received),
        release: Arc::clone(&release),
    })));
    let mut outline = f
        .send_tool(
            &f.worker,
            "outline",
            json!({"target": alias.join("live.rs")}),
            701,
            scope_dispatch,
        )
        .await;
    wait_for(|| !f.fake.calls("consent.request").is_empty()).await;
    let request = &f.fake.calls("consent.request")[0];
    assert_eq!(request["paths"][0], json!(target));
    f.fake.answer(
        request["call_key"].as_str().unwrap(),
        json!({"state":"settled", "outcome":"allow_scope"}),
    );
    tokio::time::timeout(Duration::from_secs(30), received.notified())
        .await
        .unwrap();
    let zoom = f
        .tool(
            "zoom",
            json!({"batch":[{"target": target, "symbols":"retained"}]}),
            702,
        )
        .await;
    release.notify_one();
    assert!(text(&zoom).contains("retained"), "{zoom}");
    assert_eq!(
        f.fake.calls("consent.request").len(),
        1,
        "zoom must not file another ask"
    );
    assert_eq!(f.worker_grants().len(), 1);
    let reply = tokio::time::timeout(Duration::from_secs(30), outline.recv())
        .await
        .unwrap()
        .unwrap();
    let reply: Value = serde_json::from_slice(&reply.body).unwrap();
    assert!(text(&reply).contains("retained"), "{reply}");
}

#[tokio::test]
async fn consent_scope_read_admits_sibling_read_without_asking() {
    let _lock = CONSENT_TEST_LOCK.lock().await;
    let f = fixture(FakeCingulate::up());
    let sibling = f.head_root.join("sibling.txt");
    std::fs::write(&sibling, "sibling contents").unwrap();
    f.allow_read_scope().await;
    let count = f.fake.calls("consent.request").len();
    let reply = f.read(&f.worker, &sibling, 203).await;
    assert!(text(&reply).contains("sibling contents"), "{reply}");
    assert_eq!(f.fake.calls("consent.request").len(), count);
}

#[tokio::test]
async fn consent_scope_read_admits_grep_without_asking() {
    let _lock = CONSENT_TEST_LOCK.lock().await;
    let f = fixture(FakeCingulate::up());
    std::fs::write(f.head_root.join("sibling.txt"), "sibling contents").unwrap();
    f.allow_read_scope().await;
    let count = f.fake.calls("consent.request").len();
    let reply = f
        .tool(
            "grep",
            json!({"path": f.head_root, "pattern": "sibling contents"}),
            203,
        )
        .await;
    assert!(text(&reply).contains("sibling contents"), "{reply}");
    assert_eq!(f.fake.calls("consent.request").len(), count);
}

#[tokio::test]
async fn consent_scope_read_does_not_admit_write() {
    let _lock = CONSENT_TEST_LOCK.lock().await;
    let f = fixture(FakeCingulate::up());
    f.allow_read_scope().await;
    let target = f.head_root.join("shared.txt");
    let reply = f
        .tool(
            "write",
            json!({"filePath": target, "content": "changed"}),
            203,
        )
        .await;
    assert_eq!(code(&reply), "access_pending", "{reply}");
    assert_eq!(
        std::fs::read_to_string(&target).unwrap(),
        "head-owned contents\n"
    );
}

#[tokio::test]
async fn consent_scope_write_folder_admits_subfolders_and_refuses_sibling_and_symlink_escape() {
    let _lock = CONSENT_TEST_LOCK.lock().await;
    let f = fixture(FakeCingulate::up());
    set_hold_budget_for_test(Some(Duration::from_millis(100)));
    let target = f.head_root.join("shared.txt");
    let args = json!({"path": target, "content": "first write\n"});
    let pending = f.tool("write", args.clone(), 301).await;
    assert_eq!(code(&pending), "access_pending", "{pending}");
    // The card offers the file (allow once) and its folder (allow scope).
    let request = f.fake.calls("consent.request")[0].clone();
    assert_eq!(request["operation"], "write");
    assert_eq!(request["paths"], json!([target]));
    assert_eq!(
        request["pattern"],
        json!(folder_pattern(&f.head_root))
    );
    assert_eq!(request["reason"], "Covers reading and changing everything in this folder and the folders in it. Places that are always closed, such as saved logins, stay closed.");
    assert_eq!(request["head_policy"], "allow");
    f.fake.answer(
        request["call_key"].as_str().unwrap(),
        json!({"state":"settled", "outcome":"allow_scope", "answered_by":"user"}),
    );
    let allowed = f
        .settled_reply(f.send_tool(&f.worker, "write", args, 302, scope_dispatch))
        .await;
    assert_ne!(code(&allowed), "access_pending", "{allowed}");
    assert_eq!(std::fs::read_to_string(&target).unwrap(), "first write\n");
    assert_eq!(
        f.worker_grants(),
        vec![AccessGrant {
            path: f.head_root.clone(),
            kind: GrantKind::Subtree,
            operation: AccessOperation::Write,
        }]
    );
    let asked = f.fake.calls("consent.request").len();

    let nested = f.head_root.join("sub").join("deeper");
    std::fs::create_dir_all(&nested).unwrap();
    let reply = f
        .tool(
            "write",
            json!({"path": nested.join("new.txt"), "content": "nested write\n"}),
            303,
        )
        .await;
    assert_ne!(code(&reply), "access_pending", "{reply}");
    assert_eq!(
        std::fs::read_to_string(nested.join("new.txt")).unwrap(),
        "nested write\n"
    );
    assert_eq!(f.fake.calls("consent.request").len(), asked);

    let sibling = f.dir.path().join("sibling");
    std::fs::create_dir_all(&sibling).unwrap();
    let reply = f
        .tool(
            "write",
            json!({"path": sibling.join("new.txt"), "content": "sibling write\n"}),
            304,
        )
        .await;
    assert_eq!(code(&reply), "access_pending", "{reply}");
    assert!(!sibling.join("new.txt").exists());

    // A link inside the granted folder resolves to its target, which is
    // judged on its own: neither a linked directory nor a linked file
    // outside the folder is covered.
    link_folder(&sibling, &f.head_root.join("escape"));
    let reply = f
        .tool(
            "write",
            json!({"path": f.head_root.join("escape/through.txt"), "content": "escaped\n"}),
            305,
        )
        .await;
    assert_eq!(code(&reply), "access_pending", "{reply}");
    assert!(!sibling.join("through.txt").exists());
    // Making a link to a file needs a special right on Windows.
    #[cfg(unix)]
    {
        let elsewhere = f.dir.path().join("elsewhere.txt");
        std::os::unix::fs::symlink(&elsewhere, f.head_root.join("link.txt")).unwrap();
        let reply = f
            .tool(
                "write",
                json!({"path": f.head_root.join("link.txt"), "content": "escaped\n"}),
                306,
            )
            .await;
        assert_eq!(code(&reply), "access_pending", "{reply}");
        assert_eq!(
            std::fs::read_to_string(&elsewhere).unwrap(),
            "unheld contents\n"
        );
    }
}

#[tokio::test]
async fn consent_scope_read_does_not_admit_parent() {
    let _lock = CONSENT_TEST_LOCK.lock().await;
    let f = fixture(FakeCingulate::up());
    f.allow_read_scope().await;
    let reply = f.read(&f.worker, f.head_root.parent().unwrap(), 203).await;
    assert_eq!(code(&reply), "access_pending", "{reply}");
}

#[tokio::test]
async fn consent_scope_read_preserves_floor_denial() {
    let _lock = CONSENT_TEST_LOCK.lock().await;
    let f = fixture(FakeCingulate::up());
    let secret = f.head_root.join("secret.txt");
    std::fs::write(&secret, "credential").unwrap();
    f.ctx
        .update_config(|config| config.sandbox.read_deny.push(secret.clone()));
    f.allow_read_scope().await;
    let count = f.fake.calls("consent.request").len();
    let reply = f.read(&f.worker, &secret, 203).await;
    assert_eq!(code(&reply), "denied_floor", "{reply}");
    assert!(!text(&reply).contains("credential"));
    assert_eq!(f.fake.calls("consent.request").len(), count);
}

#[tokio::test]
async fn consent_scope_card_matches_stored_directory() {
    let _lock = CONSENT_TEST_LOCK.lock().await;
    let f = fixture(FakeCingulate::up());
    f.allow_read_scope().await;
    let request = &f.fake.calls("consent.request")[0];
    assert_eq!(
        request["pattern"],
        json!(folder_pattern(&f.head_root))
    );
    assert_eq!(request["paths"], json!([f.head_root.join("shared.txt")]));
    assert_eq!(request["tool"], "read");
    assert_eq!(request["operation"], "read");
    assert_read_tree_scope_label(request["reason"].as_str().unwrap());
    assert_eq!(
        f.worker_grants(),
        vec![AccessGrant {
            path: f.head_root.clone(),
            kind: GrantKind::Subtree,
            operation: AccessOperation::Read,
        }]
    );
}

#[tokio::test]
async fn worker_read_repository_scope_covers_manifest_tests_and_open_asks() {
    let _lock = CONSENT_TEST_LOCK.lock().await;
    let f = fixture(FakeCingulate::up());
    std::fs::create_dir(f.head_root.join(".git")).unwrap();
    std::fs::create_dir(f.head_root.join("src")).unwrap();
    std::fs::create_dir(f.head_root.join("tests")).unwrap();
    let source = f.head_root.join("src").join("lib.rs");
    let manifest = f.head_root.join("Cargo.toml");
    let test = f.head_root.join("tests").join("x.rs");
    for (path, contents) in [
        (&source, "source contents"),
        (&manifest, "manifest contents"),
        (&test, "test contents"),
    ] {
        std::fs::write(path, contents).unwrap();
    }
    set_hold_budget_for_test(Some(Duration::from_secs(5)));
    let mut source_reply = f.send_read(&f.worker, &source, 901).await;
    let mut manifest_reply = f.send_read(&f.worker, &manifest, 902).await;
    let mut test_reply = f.send_read(&f.worker, &test, 903).await;
    wait_for(|| {
        f.asks()
            .iter()
            .filter(|ask| ask.elicitation_id.is_some())
            .count()
            == 3
    })
    .await;
    let requests = f.fake.calls("consent.request");
    let source_key = call_key_for_file(&requests, "lib.rs");
    let source_card = requests
        .iter()
        .find(|request| request["call_key"] == source_key)
        .unwrap();
    assert_eq!(
        source_card["pattern"],
        folder_pattern(&f.head_root)
    );
    assert_eq!(source_card["paths"], json!([source]));
    assert_read_tree_scope_label(source_card["reason"].as_str().unwrap());
    f.fake.answer(
        &source_key,
        json!({"state":"settled", "outcome":"allow_scope", "answered_by":"user"}),
    );
    for (replies, expected) in [
        (&mut source_reply, "source contents"),
        (&mut manifest_reply, "manifest contents"),
        (&mut test_reply, "test contents"),
    ] {
        let reply = tokio::time::timeout(Duration::from_secs(30), replies.recv())
            .await
            .expect("one repository approval resumes every covered read")
            .unwrap();
        let reply: Value = serde_json::from_slice(&reply.body).unwrap();
        assert!(text(&reply).contains(expected), "{reply}");
    }
    assert_eq!(f.fake.calls("consent.withdraw").len(), 2);
    assert!(f.asks().is_empty());
    assert_eq!(
        f.worker_grants(),
        vec![AccessGrant {
            path: f.head_root.clone(),
            kind: GrantKind::Subtree,
            operation: AccessOperation::Read,
        }]
    );
    let requests = f.fake.calls("consent.request");
    let distinct_card_keys: std::collections::HashSet<_> = requests
        .iter()
        .map(|request| request["call_key"].as_str().unwrap())
        .collect();
    assert_eq!(distinct_card_keys.len(), 3);
    let request_count = requests.len();
    for (path, expected, corr) in [
        (&manifest, "manifest contents", 904),
        (&test, "test contents", 905),
    ] {
        let reply = f.read(&f.worker, path, corr).await;
        assert!(text(&reply).contains(expected), "{reply}");
    }
    assert_eq!(f.fake.calls("consent.request").len(), request_count);
}

#[tokio::test]
async fn worker_read_repository_scope_leaves_write_asks_at_the_folder() {
    let _lock = CONSENT_TEST_LOCK.lock().await;
    let f = fixture(FakeCingulate::up());
    std::fs::create_dir(f.head_root.join(".git")).unwrap();
    let parent = f.head_root.join("src");
    std::fs::create_dir(&parent).unwrap();
    let target = parent.join("lib.rs");
    set_hold_budget_for_test(Some(Duration::from_millis(100)));
    let reply = f
        .tool(
            "write",
            json!({"path": target, "content":"new contents"}),
            901,
        )
        .await;
    assert_eq!(code(&reply), "access_pending", "{reply}");
    let request = &f.fake.calls("consent.request")[0];
    assert_eq!(request["pattern"], folder_pattern(&parent));
    assert_eq!(request["reason"], WRITE_TREE_SCOPE_REASON);
    let (mut prep, _) = open_prepared(f.asks().pop().unwrap()).unwrap();
    assert_eq!(advertised_scope(&prep).unwrap().path, parent);
    prep.request["pattern"] = json!(folder_pattern(&f.head_root));
    assert_eq!(
        advertised_scope(&prep),
        None,
        "write cards cannot widen to ancestors"
    );
}

#[tokio::test]
async fn head_repository_scope_saves_read_and_write_access_across_folders() {
    let _lock = CONSENT_TEST_LOCK.lock().await;
    for (tool, operation) in [
        ("read", AccessOperation::Read),
        ("write", AccessOperation::Write),
    ] {
        let f = fixture(FakeCingulate::up());
        f.ctx.update_config(|config| {
            config.file_access.outside_project = aft_base::config::OutsideProject::Ask
        });
        let repo = aft_base::policy_path::policy_path(&f.dir.path().join("other-repo"));
        for folder in [".git", "src", "tests"] {
            std::fs::create_dir_all(repo.join(folder)).unwrap();
        }
        let first = repo.join("src/first.txt");
        let second = repo.join("tests/second.txt");
        let outside = f.dir.path().join("elsewhere.txt");
        for path in [&first, &second] {
            std::fs::write(path, "original contents").unwrap();
        }
        let args = |path: &Path| {
            if tool == "read" {
                json!({"path": path})
            } else {
                json!({"path": path, "content": "new contents"})
            }
        };
        let send = |path, corr| f.send_tool(&f.head, tool, args(path), corr, scope_dispatch);
        set_hold_budget_for_test(Some(Duration::from_millis(100)));
        let pending = receive_tool_reply(send(&first, 901).await).await;
        assert_eq!(code(&pending), "access_pending", "{pending}");
        let requests = f.fake.calls("consent.request");
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0]["pattern"], folder_pattern(&repo));
        f.fake.answer(
            requests[0]["call_key"].as_str().unwrap(),
            json!({"state":"settled", "outcome":"allow_scope", "answered_by":"user"}),
        );
        let allowed = f.settled_reply(send(&first, 902)).await;
        let request_count = f.fake.calls("consent.request").len();
        let next = receive_tool_reply(send(&second, 903).await).await;
        assert_eq!(f.fake.calls("consent.request").len(), request_count);
        for (path, reply) in [(&first, allowed), (&second, next)] {
            if tool == "read" {
                assert!(text(&reply).contains("original contents"), "{reply}");
            } else {
                assert_eq!(
                    std::fs::read_to_string(path).unwrap(),
                    "new contents",
                    "{reply}"
                );
            }
        }
        let db = f.ctx.db().unwrap();
        let grants = aft_engine::db::access_grants::list(
            &db.lock().unwrap(),
            &access_grants::scope_key(&f.head),
        )
        .unwrap();
        assert_eq!(grants, vec![AccessGrant { path: repo, kind: GrantKind::Subtree, operation }]);
        let unrelated = receive_tool_reply(send(&outside, 904).await).await;
        assert_eq!(code(&unrelated), "access_pending", "{unrelated}");
        assert_eq!(f.fake.calls("consent.request").len(), request_count + 1);
    }
}

#[tokio::test]
async fn head_repository_scope_keeps_the_directory_on_an_existing_write_card() {
    let _lock = CONSENT_TEST_LOCK.lock().await;
    let f = fixture(FakeCingulate::up());
    let repo = aft_base::policy_path::policy_path(&f.dir.path().join("second-checkout"));
    let parent = repo.join("src");
    std::fs::create_dir_all(&parent).unwrap();
    let path = parent.join("lib.rs");
    let send = |corr| {
        f.send_tool(
            &f.head,
            "write",
            json!({"path": path, "content": "saved"}),
            corr,
            scope_dispatch,
        )
    };
    set_hold_budget_for_test(Some(Duration::from_millis(100)));
    let pending = receive_tool_reply(send(901).await).await;
    assert_eq!(code(&pending), "access_pending", "{pending}");
    let request = &f.fake.calls("consent.request")[0];
    assert_eq!(request["pattern"], folder_pattern(&parent));
    std::fs::create_dir(repo.join(".git")).unwrap();
    f.fake.answer(
        request["call_key"].as_str().unwrap(),
        json!({"state":"settled", "outcome":"allow_scope", "answered_by":"user"}),
    );
    let reply = f.settled_reply(send(902)).await;
    assert_eq!(std::fs::read_to_string(path).unwrap(), "saved", "{reply}");
    let db = f.ctx.db().unwrap();
    let grants = aft_engine::db::access_grants::list(
        &db.lock().unwrap(),
        &access_grants::scope_key(&f.head),
    )
    .unwrap();
    assert_eq!(grants, vec![AccessGrant {
        path: parent,
        kind: GrantKind::Subtree,
        operation: AccessOperation::Write,
    }]);
}

#[test]
fn head_repository_scope_keeps_the_same_protections_as_a_folder_grant() {
    use aft_base::config::{Config, SandboxMode};
    use aft_engine::access_policy::directory_scope::head_file_scope;
    use aft_engine::access_policy::{AccessDecision, AccessDenial};

    let _lock = CONSENT_TEST_LOCK.blocking_lock();
    let _budget = DirectoryScopeProbeBudgetOverride::generous();
    let dir = fixture_dir();
    let root = aft_base::policy_path::policy_path(dir.path());
    let repo = root.join("repo");
    let home = root.join("home");
    for folder in [".git/hooks", ".cortexkit", "src"] {
        std::fs::create_dir_all(repo.join(folder)).unwrap();
    }
    let mut protected_reads = vec!["private/saved"];
    #[cfg(unix)]
    {
        // The repository grant must not open the target of a saved login's symlink.
        let key = repo.join("login-key");
        std::fs::write(&key, "credential fixture").unwrap();
        std::fs::create_dir(&home).unwrap();
        std::os::unix::fs::symlink(&key, home.join(".netrc")).unwrap();
    }
    if cfg!(unix) {
        protected_reads.push("login-key");
    }
    let old = directory_scope(&AccessGrant {
        path: repo.join("README.md"),
        kind: GrantKind::File,
        operation: AccessOperation::Write,
    });
    let new = head_file_scope(&AccessGrant {
        path: repo.join("src/lib.rs"),
        kind: GrantKind::File,
        operation: AccessOperation::Write,
    });
    assert_eq!(old.path, repo);
    assert_eq!(old.kind, GrantKind::Subtree);
    let mut config = Config::default();
    config.sandbox.read_deny = vec![repo.join("private")];
    for controls in [None, Some(SandboxMode::Strict)] {
        for grant in [&old, &new] {
            let mut policy = AccessPolicy::from_config(
                &config,
                &root.join("store"),
                vec![root.join("main")],
                &home,
            );
            policy.install_scope_grants(vec![grant.clone()], store::ScopeRole::Head);
            policy.set_project_control_mode(controls);
            let allowed = repo.join("src/lib.rs");
            assert_eq!(
                policy.decide_file_write(&allowed, &allowed, false),
                AccessDecision::Allow
            );
            for protected in [
                ".git/hooks/pre-commit",
                ".git/config",
                ".cortexkit/aft.jsonc",
                ".zshrc",
            ] {
                let path = repo.join(protected);
                let expected = if controls.is_some() {
                    AccessDecision::Deny(AccessDenial::ProjectControl)
                } else {
                    AccessDecision::Allow
                };
                assert_eq!(policy.decide_file_write(&path, &path, false), expected, "{path:?}");
            }
            for protected in &protected_reads {
                let path = repo.join(protected);
                for operation in [AccessOperation::Read, AccessOperation::Write] {
                    assert_eq!(
                        policy.decide_resolved(operation, &path, false),
                        AccessDecision::Deny(AccessDenial::Floor),
                        "{path:?}"
                    );
                }
            }
        }
    }
}

#[cfg(unix)]
#[test]
fn worker_read_repository_scope_home_repository_falls_back_to_folder() {
    let _lock = CONSENT_TEST_LOCK.blocking_lock();
    let _probe = DirectoryScopeProbeBudgetOverride::generous();
    let dir = fixture_dir();
    let outer = aft_base::policy_path::policy_path(dir.path());
    let home = outer.join("home");
    let parent = home.join("project/src");
    std::fs::create_dir_all(&parent).unwrap();
    std::fs::create_dir(outer.join(".git")).unwrap();
    std::fs::write(home.join(".git"), "gitdir: elsewhere").unwrap();
    let folder = directory_scope(&AccessGrant {
        path: parent.join("lib.rs"),
        kind: GrantKind::File,
        operation: AccessOperation::Read,
    });
    assert_eq!(folder.path, parent);
    let repository = repository_scope_with(&parent, |root| {
        probe_directory_scope_at_home(root, &home, |_, _| Some(false)) == Ok(true)
    });
    assert_eq!(
        repository, None,
        "home must not select an outer repository either"
    );
    assert_eq!(repository.unwrap_or_else(|| folder.path.clone()), parent);
}

#[cfg(unix)]
#[test]
fn worker_read_repository_scope_without_repository_keeps_folder() {
    let _lock = CONSENT_TEST_LOCK.blocking_lock();
    let _probe = DirectoryScopeProbeBudgetOverride::generous();
    let dir = fixture_dir();
    let parent = aft_base::policy_path::policy_path(&dir.path().join("plain/src"));
    std::fs::create_dir_all(&parent).unwrap();
    assert_eq!(repository_scope_with(&parent, |_| true), None);
    let grant = AccessGrant {
        path: parent.join("lib.rs"),
        kind: GrantKind::File,
        operation: AccessOperation::Read,
    };
    let scope = worker_read_scope(&grant);
    assert_eq!(scope, directory_scope(&grant));
    assert_eq!(scope.path, parent);
}

#[cfg(unix)]
#[test]
fn worker_read_repository_scope_nested_submodule_uses_its_git_file() {
    let _lock = CONSENT_TEST_LOCK.blocking_lock();
    let _probe = DirectoryScopeProbeBudgetOverride::generous();
    let dir = fixture_dir();
    let repo = aft_base::policy_path::policy_path(&dir.path().join("repo"));
    let submodule = repo.join("modules/inner");
    std::fs::create_dir_all(submodule.join("src")).unwrap();
    std::fs::create_dir(repo.join(".git")).unwrap();
    std::fs::write(submodule.join(".git"), "gitdir: ../../.git/modules/inner").unwrap();
    let scope = worker_read_scope(&AccessGrant {
        path: submodule.join("src/lib.rs"),
        kind: GrantKind::File,
        operation: AccessOperation::Read,
    });
    assert_eq!(scope.path, submodule);
    assert_eq!(scope.kind, GrantKind::Subtree);
    assert!(!scope.covers(AccessOperation::Read, &repo.join("Cargo.toml")));
}

#[cfg(unix)]
#[test]
fn worker_read_repository_scope_still_denies_protected_and_configured_paths() {
    use aft_engine::access_policy::AccessDecision;

    let _lock = CONSENT_TEST_LOCK.blocking_lock();
    let _probe = DirectoryScopeProbeBudgetOverride::generous();
    let dir = fixture_dir();
    let repo = aft_base::policy_path::policy_path(&dir.path().join("repo"));
    std::fs::create_dir_all(repo.join("src")).unwrap();
    std::fs::create_dir(repo.join(".git")).unwrap();
    let scope = worker_read_scope(&AccessGrant {
        path: repo.join("src/lib.rs"),
        kind: GrantKind::File,
        operation: AccessOperation::Read,
    });
    assert_eq!(scope.path, repo);
    let mut config = aft_base::config::Config::default();
    config.sandbox.read_deny = vec![repo.join("private")];
    let mut policy = AccessPolicy::from_config(&config, &dir.path().join("store"), vec![], &repo);
    policy.install_scope_grants(vec![scope], store::ScopeRole::Worker);
    assert_eq!(
        policy.decide(AccessOperation::Read, &repo.join("Cargo.toml"), false),
        AccessDecision::Allow
    );
    for path in [repo.join(".ssh/id_ed25519"), repo.join("private/secret")] {
        assert_eq!(
            policy.decide(AccessOperation::Read, &path, false),
            AccessDecision::Deny(aft_engine::access_policy::AccessDenial::Floor)
        );
    }
    assert_ne!(
        policy.decide(AccessOperation::Write, &repo.join("Cargo.toml"), false),
        AccessDecision::Allow
    );
}

#[tokio::test]
async fn worker_read_repository_scope_does_not_widen_existing_folder_cards_or_grants() {
    let _lock = CONSENT_TEST_LOCK.lock().await;
    let f = fixture(FakeCingulate::up());
    let parent = f.head_root.join("src");
    std::fs::create_dir(&parent).unwrap();
    let source = parent.join("lib.rs");
    std::fs::write(&source, "source contents").unwrap();
    set_hold_budget_for_test(Some(Duration::from_millis(100)));
    assert_eq!(
        code(&f.read(&f.worker, &source, 901).await),
        "access_pending"
    );
    let request = f.fake.calls("consent.request")[0].clone();
    assert_eq!(request["pattern"], folder_pattern(&parent));
    // Discovering a repository later must not change an already displayed card.
    std::fs::create_dir(f.head_root.join(".git")).unwrap();
    f.fake.answer(
        request["call_key"].as_str().unwrap(),
        json!({"state":"settled", "outcome":"allow_scope", "answered_by":"user"}),
    );
    let reply = f.settled_read(&f.worker, &source, 902).await;
    assert!(text(&reply).contains("source contents"), "{reply}");
    assert_eq!(
        f.worker_grants(),
        vec![AccessGrant {
            path: parent.clone(),
            kind: GrantKind::Subtree,
            operation: AccessOperation::Read,
        }]
    );
    let manifest = f.head_root.join("Cargo.toml");
    std::fs::write(&manifest, "manifest contents").unwrap();
    set_hold_budget_for_test(Some(Duration::from_millis(100)));
    assert_eq!(
        code(&f.read(&f.worker, &manifest, 903).await),
        "access_pending"
    );
    assert_eq!(f.worker_grants()[0].path, parent);
    assert_eq!(
        f.fake.calls("consent.request").len(),
        3,
        "old card is resent unchanged, then the manifest asks separately"
    );
}

#[tokio::test]
async fn consent_scope_old_pending_file_is_not_widened() {
    let _lock = CONSENT_TEST_LOCK.lock().await;
    let f = fixture(FakeCingulate::up());
    set_hold_budget_for_test(Some(Duration::from_millis(100)));
    let target = f.head_root.join("shared.txt");
    assert_eq!(
        code(&f.read(&f.worker, &target, 201).await),
        "access_pending"
    );
    let record = f.asks().pop().unwrap();
    let mut old_request = record.request.unwrap();
    old_request["pattern"] = json!(target);
    old_request["reason"] = json!("read needs to read a path outside this route's roots");
    let old_grant = record.pending.unwrap().file().unwrap().clone();
    {
        let db = f.ctx.db().unwrap();
        asks::open(
            &db.lock().unwrap(),
            &record.key,
            record.call_key.as_deref().unwrap(),
            &record.selector,
            &old_request,
            &old_grant,
            aft_engine::db::call_ledger::now_ms(),
        )
        .unwrap();
    }
    f.fake.answer(
        record.call_key.as_deref().unwrap(),
        json!({"state":"settled", "outcome":"allow_scope", "answered_by":"user"}),
    );
    let allowed = f.settled_read(&f.worker, &target, 202).await;
    assert!(text(&allowed).contains("head-owned contents"), "{allowed}");
    assert_eq!(f.worker_grants(), vec![old_grant]);
    assert_eq!(f.fake.calls("consent.request")[1]["pattern"], json!(target));
    let sibling = f.head_root.join("sibling.txt");
    std::fs::write(&sibling, "sibling contents").unwrap();
    assert_eq!(
        code(&f.read(&f.worker, &sibling, 203).await),
        "access_pending"
    );
}

#[tokio::test]
async fn consent_scope_persisted_non_parent_pattern_is_refused() {
    let _lock = CONSENT_TEST_LOCK.lock().await;
    for offer_ancestor in [false, true] {
        let f = fixture(FakeCingulate::up());
        set_hold_budget_for_test(Some(Duration::from_millis(100)));
        let target = f.head_root.join("shared.txt");
        assert_eq!(
            code(&f.read(&f.worker, &target, 201).await),
            "access_pending"
        );
        let record = f.asks().pop().unwrap();
        let mut request = record.request.unwrap();
        let directory = if offer_ancestor {
            f.head_root.parent().unwrap().to_path_buf()
        } else {
            f.head_root.join("unrelated")
        };
        request["pattern"] = json!(folder_pattern(&directory));
        {
            let db = f.ctx.db().unwrap();
            asks::open(
                &db.lock().unwrap(),
                &record.key,
                record.call_key.as_deref().unwrap(),
                &record.selector,
                &request,
                record.pending.as_ref().unwrap().file().unwrap(),
                aft_engine::db::call_ledger::now_ms(),
            )
            .unwrap();
        }
        f.fake.answer(
            record.call_key.as_deref().unwrap(),
            json!({"state":"settled", "outcome":"allow_scope", "answered_by":"head"}),
        );
        let declined = f.settled_read(&f.worker, &target, 202).await;
        assert_eq!(code(&declined), "access_declined", "{declined}");
        assert!(!text(&declined).contains("head-owned contents"));
        assert!(f.worker_grants().is_empty());
        assert!(f.asks().is_empty());
    }
}

#[tokio::test]
async fn consent_scope_head_file_grant_allows_once_without_delegating_directory() {
    let _lock = CONSENT_TEST_LOCK.lock().await;
    let f = fixture(FakeCingulate::up());
    set_hold_budget_for_test(Some(Duration::from_millis(100)));
    // Consent requests and stored grants use canonical policy paths.
    let target = aft_base::policy_path::policy_path(&f.dir.path().join("elsewhere.txt"));
    {
        let db = f.ctx.db().unwrap();
        aft_engine::db::access_grants::insert(
            &db.lock().unwrap(),
            &access_grants::scope_key(&f.head),
            &AccessGrant {
                path: target.clone(),
                kind: GrantKind::File,
                operation: AccessOperation::Read,
            },
        )
        .unwrap();
    }
    assert_eq!(
        code(&f.read(&f.worker, &target, 201).await),
        "access_pending"
    );
    let request = &f.fake.calls("consent.request")[0];
    assert_eq!(request["head_policy"], "allow");
    assert_eq!(request["pattern"], json!(target));
    assert_eq!(request["reason"], READ_FILE_SCOPE_REASON);
    f.fake.answer(
        request["call_key"].as_str().unwrap(),
        json!({
            "state":"settled", "outcome":"allow_once", "answered_by":"head",
        }),
    );
    let allowed = f.settled_read(&f.worker, &target, 202).await;
    assert!(text(&allowed).contains("unheld contents"), "{allowed}");
    assert!(f.worker_grants().is_empty());
}

#[tokio::test]
async fn consent_scope_head_file_only_scope_answer_stores_only_the_file() {
    let _lock = CONSENT_TEST_LOCK.lock().await;
    let f = fixture(FakeCingulate::up());
    set_hold_budget_for_test(Some(Duration::from_millis(100)));
    // Consent requests and stored grants use canonical policy paths.
    let target = aft_base::policy_path::policy_path(&f.dir.path().join("elsewhere.txt"));
    let grant = AccessGrant {
        path: target.clone(),
        kind: GrantKind::File,
        operation: AccessOperation::Read,
    };
    {
        let db = f.ctx.db().unwrap();
        aft_engine::db::access_grants::insert_with_source(
            &db.lock().unwrap(),
            &access_grants::scope_key(&f.head),
            &grant,
            None,
            None,
        )
        .unwrap();
    }
    assert_eq!(
        code(&f.read(&f.worker, &target, 201).await),
        "access_pending"
    );
    let request = &f.fake.calls("consent.request")[0];
    assert_eq!(request["pattern"], json!(target));
    assert_eq!(request["head_policy"], "allow");
    f.fake.answer(
        request["call_key"].as_str().unwrap(),
        json!({
            "state":"settled", "outcome":"allow_scope", "answered_by":"head",
        }),
    );
    let allowed = f.settled_read(&f.worker, &target, 202).await;
    assert!(text(&allowed).contains("unheld contents"), "{allowed}");
    assert_eq!(f.worker_grants(), vec![grant]);
    let source: Option<String> = f
        .ctx
        .db()
        .unwrap()
        .lock()
        .unwrap()
        .query_row(
            "SELECT source FROM access_grants WHERE scope_ref=?1",
            [&f.worker.scope.as_ref().unwrap().scope_ref],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(source.as_deref(), Some("unknown"),
        "a legacy head grant cannot establish person-given authority, but the new answer has a recorded source");
    let listed =
        aft_subc::testing::permissions::list(&f.ctx.db().unwrap().lock().unwrap(), None, &[])
            .unwrap();
    let row = listed["grants"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["holder"]["scope_ref"] == f.worker.scope.as_ref().unwrap().scope_ref)
        .unwrap();
    assert_eq!(row["source"], "unknown");
    assert!(row["granted_at_ms"].is_i64());
    assert!(
        row.get("granted_at_bound").is_none(),
        "new unknown-source answers have exact recorded times"
    );
    let sibling = f.dir.path().join("sibling.txt");
    std::fs::write(&sibling, "sibling contents").unwrap();
    assert_eq!(
        code(&f.read(&f.worker, &sibling, 203).await),
        "access_pending"
    );
}

#[tokio::test]
async fn consent_scope_head_directory_still_delegates_directory() {
    let _lock = CONSENT_TEST_LOCK.lock().await;
    let f = fixture(FakeCingulate::up());
    set_hold_budget_for_test(Some(Duration::from_millis(100)));
    let target = f.head_root.join("shared.txt");
    assert_eq!(
        code(&f.read(&f.worker, &target, 201).await),
        "access_pending"
    );
    let request = &f.fake.calls("consent.request")[0];
    assert_eq!(request["pattern"], folder_pattern(&f.head_root));
    assert_eq!(request["head_policy"], "allow");
    f.fake.answer(
        request["call_key"].as_str().unwrap(),
        json!({
            "state":"settled", "outcome":"allow_scope", "answered_by":"head",
        }),
    );
    let allowed = f.settled_read(&f.worker, &target, 202).await;
    assert!(text(&allowed).contains("head-owned contents"), "{allowed}");
    assert_eq!(
        f.worker_grants(),
        vec![AccessGrant {
            path: f.head_root.clone(),
            kind: GrantKind::Subtree,
            operation: AccessOperation::Read,
        }]
    );
    let source: String = f
        .ctx
        .db()
        .unwrap()
        .lock()
        .unwrap()
        .query_row(
            "SELECT source FROM access_grants WHERE scope_ref=?1",
            [&f.worker.scope.as_ref().unwrap().scope_ref],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(source, "head_policy");
}

fn scope_probe_call(f: &Fixture, target: &Path) -> HeldCall {
    HeldCall {
        reply_deadline: Instant::now() + Duration::from_secs(5),
        identity: f.worker.clone(),
        tool: "read".into(),
        arguments: json!({"path":target}),
        request_id: "scope-probe".into(),
        executor: Arc::clone(&f.executor),
        route: RouteChannel {
            channel: 41,
            epoch: 1,
        },
        corr: 201,
        active: Arc::clone(&f.active),
        connection_cancel: f.connection_cancel.clone(),
        drain: drain::ModuleDrainWindow::default(),
        ledger_key: None,
        shell_claim: None,
    }
}

#[cfg(unix)]
async fn assert_probe_leaves_database_available(call: &HeldCall) {
    let count = tokio::time::timeout(
        Duration::from_millis(100),
        with_db(call, |conn, _| {
            conn.query_row("SELECT COUNT(*) FROM access_grants", [], |row| {
                row.get::<_, i64>(0)
            })
        }),
    )
    .await
    .expect("another database user proceeds while the scope probe is stalled");
    assert!(count.unwrap() >= 0);
}

#[cfg(unix)]
async fn wait_for_scope_probe_idle() {
    tokio::time::timeout(Duration::from_secs(30), async {
        while DIRECTORY_SCOPE_PROBE_LIMITER
            .in_flight
            .load(std::sync::atomic::Ordering::Acquire)
        {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the released filesystem helper returns its scope-probe slot");
}

#[cfg(unix)]
#[tokio::test]
async fn consent_scope_stalled_prepare_probe_is_bounded_and_releases_database() {
    let _lock = CONSENT_TEST_LOCK.lock().await;
    let f = fixture(FakeCingulate::up()).with_production_directory_scope_probe_budget();
    let target = f.head_root.join("shared.txt");
    let grant = AccessGrant {
        path: target.clone(),
        kind: GrantKind::File,
        operation: AccessOperation::Read,
    };
    let call = Arc::new(scope_probe_call(&f, &target));
    let gate = aft_base::bounded_io::stall_helper(&f.head_root);
    let running_call = Arc::clone(&call);
    let started = Instant::now();
    let task = tokio::spawn(async move {
        let route = RouteHold::new(running_call.route);
        let owner = SettlementOwner::new(&running_call);
        hold(
            &running_call,
            Permission::File(grant),
            Instant::now() + Duration::from_millis(100),
            &route,
            None,
            &owner.0,
        )
        .await
    });
    let _gate = tokio::task::spawn_blocking(move || {
        gate.reached
            .recv_timeout(Duration::from_secs(30))
            .expect("scope probe entered the bounded helper");
        gate
    })
    .await
    .unwrap();
    assert_probe_leaves_database_available(&call).await;
    let result = tokio::time::timeout(Duration::from_secs(30), task)
        .await
        .expect("scope probe has a deadline")
        .unwrap();
    assert!(started.elapsed() < Duration::from_secs(1));
    assert!(matches!(result, Hold::Answer(_)));
    let request = &f.fake.calls("consent.request")[0];
    assert_eq!(request["pattern"], json!(target));
    assert_eq!(request["reason"], READ_FILE_SCOPE_REASON);
    assert_eq!(request["head_policy"], "allow");
    drop(_gate);
    wait_for_scope_probe_idle().await;
}

#[cfg(unix)]
#[tokio::test]
async fn consent_stalled_home_scope_probe_is_single_flight_and_file_only() {
    let _lock = CONSENT_TEST_LOCK.lock().await;
    const HANG_GUARD: Duration = Duration::from_secs(60);
    let f = fixture(FakeCingulate::up());
    let home = aft_base::environment::non_empty_os_var("HOME")
        .or_else(|| aft_base::environment::non_empty_os_var("USERPROFILE"))
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .expect("an absolute home path for the scope probe");
    let gate = aft_base::bounded_io::stall_helper(&home);
    let mut tasks = tokio::task::JoinSet::new();
    let started = Instant::now();
    // More requests than the shared filesystem pool can hold must still leave
    // room for unrelated reads while home canonicalization remains blocked.
    for n in 0..72 {
        let target = f.head_root.join(format!("home-probe-{n}.txt"));
        let grant = AccessGrant {
            path: target.clone(),
            kind: GrantKind::File,
            operation: AccessOperation::Read,
        };
        let call = scope_probe_call(&f, &target);
        tasks.spawn(async move {
            let route = RouteHold::new(call.route);
            let owner = SettlementOwner::new(&call);
            let result = tokio::time::timeout(
                HANG_GUARD,
                hold(
                    &call,
                    Permission::File(grant),
                    Instant::now(),
                    &route,
                    None,
                    &owner.0,
                ),
            )
            .await
            .expect("concurrent stalled probes must finish before the hang guard");
            assert!(matches!(result, Hold::Answer(_)));
        });
    }
    while let Some(result) = tasks.join_next().await {
        result.unwrap();
    }
    let requests = f.fake.calls("consent.request");
    assert_eq!(requests.len(), 72);
    for request in requests {
        assert_eq!(request["pattern"], request["paths"][0]);
        assert_eq!(request["reason"], READ_FILE_SCOPE_REASON);
        assert_eq!(request["head_policy"], "allow");
        assert_eq!(request["operation"], "read");
    }
    gate.reached
        .try_recv()
        .expect("one stalled home probe started");
    assert!(
        gate.reached.try_recv().is_err(),
        "only one helper may probe the home"
    );
    assert!(
        started.elapsed() < HANG_GUARD,
        "concurrent probes must share their wait, not take 72 serial probe budgets"
    );
    let unrelated = f.head_root.join("unrelated.txt");
    std::fs::write(&unrelated, "unrelated read").unwrap();
    let content = aft_base::bounded_io::run(
        &unrelated,
        Some(Instant::now() + HANG_GUARD),
        std::fs::read_to_string,
    )
    .expect("stalled home probes leave shared filesystem helpers available");
    assert_eq!(content, "unrelated read");
    drop(gate);
    wait_for_scope_probe_idle().await;
    let next = AccessGrant {
        path: f.head_root.join("after-home-recovery.txt"),
        kind: GrantKind::File,
        operation: AccessOperation::Read,
    };
    assert_eq!(scope_before_db(&next, Some(subc_protocol::scope::ScopeKind::Worker)).await.kind, GrantKind::Subtree);
}

#[cfg(unix)]
#[tokio::test]
async fn consent_scope_held_probe_at_settlement_keeps_advertised_tree_and_sibling_access() {
    let _lock = CONSENT_TEST_LOCK.lock().await;
    let f = fixture(FakeCingulate::up());
    set_hold_budget_for_test(Some(Duration::from_millis(100)));
    let grant = AccessGrant {
        path: f.head_root.join("shared.txt"),
        kind: GrantKind::File,
        operation: AccessOperation::Read,
    };
    // Seed a completed probe so offering directory access does not depend on probe timing.
    directory_scope_with_probe(&grant, |_, _| Ok(true));
    let target = grant.path;
    assert_eq!(
        code(&f.read(&f.worker, &target, 201).await),
        "access_pending"
    );
    let request = &f.fake.calls("consent.request")[0];
    assert_eq!(request["pattern"], folder_pattern(&f.head_root));
    assert_read_tree_scope_label(request["reason"].as_str().unwrap());
    assert_eq!(request["head_policy"], "allow");
    // A head may answer after the directory memo expires, while another
    // filesystem probe owns the only permit.
    let probe = Arc::clone(&DIRECTORY_SCOPE_PROBES.lock().unwrap().probes[&f.head_root]);
    probe.answer.lock().unwrap().as_mut().unwrap().0 -= DIRECTORY_SCOPE_MEMO_TTL;
    wait_for_scope_probe_idle().await;
    let _permit = DIRECTORY_SCOPE_PROBE_LIMITER
        .try_acquire()
        .expect("the test owns the directory probe permit");
    // Every look at the folder now waits for the permit until its budget ends.
    // The fixture's generous budget would add up to the test's own time limit.
    let f = f.with_production_directory_scope_probe_budget();
    f.fake.answer(
        request["call_key"].as_str().unwrap(),
        json!({"state":"settled", "outcome":"allow_scope", "answered_by":"head"}),
    );
    let allowed = f.settled_read(&f.worker, &target, 202).await;
    assert!(text(&allowed).contains("head-owned contents"), "{allowed}");
    assert_eq!(
        f.worker_grants(),
        vec![AccessGrant {
            path: f.head_root.clone(),
            kind: GrantKind::Subtree,
            operation: AccessOperation::Read,
        }]
    );
    let count = f.fake.calls("consent.request").len();
    let sibling = f.head_root.join("sibling.txt");
    std::fs::write(&sibling, "sibling contents").unwrap();
    let reply = f.read(&f.worker, &sibling, 203).await;
    assert!(text(&reply).contains("sibling contents"), "{reply}");
    assert_eq!(f.fake.calls("consent.request").len(), count);
}

#[tokio::test]
async fn consent_scope_write_cards_keep_the_original_capability() {
    let _lock = CONSENT_TEST_LOCK.lock().await;
    let f = fixture(FakeCingulate::up());
    let db = f.ctx.db().unwrap();
    for (kind, path, expected_reason, expected_pattern) in [
        (GrantKind::File, f.head_root.join("shared.txt"),
         "Covers reading and changing this file only.",
         f.head_root.join("shared.txt").to_string_lossy().into_owned()),
        (GrantKind::Subtree, f.head_root.clone(),
         "Covers reading and changing everything in this folder and the folders in it. Places that are always closed, such as saved logins, stay closed.",
         folder_pattern(&f.head_root)),
    ] {
        let grant = AccessGrant { path: path.clone(), kind, operation: AccessOperation::Write };
        let Prep::Ask(prep) = prepare(&db, &f.ctx, &f.worker, "write", &json!({"path":path}), &grant, &grant, None, false).unwrap() else {
            panic!("expected a fresh write card");
        };
        assert_eq!(prep.request["pattern"], expected_pattern);
        assert_eq!(prep.request["reason"], expected_reason);
        assert_eq!(prep.request["operation"], "write");
        assert_eq!(advertised_scope(&prep), Some(grant));
        FakeAccessRequest::decode(&prep.request).unwrap();
    }
}

#[test]
fn consent_scope_home_file_stays_file_only() {
    // The root-alias scan limiter is process-wide; serialize with every
    // other consent test that can reach it.
    let _lock = CONSENT_TEST_LOCK.blocking_lock();
    assert_file_only_read_scope(test_home().join("x"));
}

#[cfg(unix)]
#[test]
fn consent_scope_etc_hosts_stays_file_only() {
    // The root-alias scan limiter is process-wide; serialize with every
    // other consent test that can reach it.
    let _lock = CONSENT_TEST_LOCK.blocking_lock();
    assert_file_only_read_scope(aft_base::policy_path::policy_path(Path::new("/etc/hosts")));
}

#[cfg(unix)]
#[test]
fn consent_scope_root_file_stays_file_only() {
    // The root-alias scan limiter is process-wide; serialize with every
    // other consent test that can reach it.
    let _lock = CONSENT_TEST_LOCK.blocking_lock();
    assert_file_only_read_scope(PathBuf::from("/x"));
}

fn assert_file_only_read_scope(path: PathBuf) {
    let original = AccessGrant {
        path,
        kind: GrantKind::File,
        operation: AccessOperation::Read,
    };
    let scope = directory_scope(&original);
    assert_eq!(scope, original);
    assert_eq!(scope_reason(&scope), "Covers reading this file only.");
    assert_eq!(pattern(&scope), original.path.to_string_lossy());
}

/// A write ask for `path` offers the file only. A write in an ordinary nested
/// directory is checked first and must offer its folder, so the file-only
/// answer below comes from the directory rules rather than from write asks
/// never offering a folder.
#[cfg(unix)]
fn assert_file_only_write_scope(path: PathBuf) {
    let dir = fixture_dir();
    let nested = aft_base::policy_path::policy_path(&dir.path().join("nested/src"));
    std::fs::create_dir_all(&nested).unwrap();
    let control = directory_scope(&AccessGrant {
        path: nested.join("lib.rs"),
        kind: GrantKind::File,
        operation: AccessOperation::Write,
    });
    assert_eq!(
        control,
        AccessGrant {
            path: nested,
            kind: GrantKind::Subtree,
            operation: AccessOperation::Write,
        }
    );
    let original = AccessGrant {
        path,
        kind: GrantKind::File,
        operation: AccessOperation::Write,
    };
    let scope = directory_scope(&original);
    assert_eq!(scope, original);
    assert_eq!(scope_reason(&scope), "Covers reading and changing this file only.");
    assert_eq!(pattern(&scope), original.path.to_string_lossy());
}

fn test_home() -> PathBuf {
    let home = aft_base::environment::non_empty_os_var("HOME")
        .or_else(|| aft_base::environment::non_empty_os_var("USERPROFILE"))
        .map(PathBuf::from)
        .expect("the test runner supplies a home directory");
    aft_base::policy_path::policy_path(&home)
}

#[cfg(unix)]
#[test]
fn consent_scope_write_home_file_stays_file_only() {
    let _lock = CONSENT_TEST_LOCK.blocking_lock();
    assert_file_only_write_scope(test_home().join("x"));
}

#[cfg(unix)]
#[test]
fn consent_scope_write_home_ancestor_file_stays_file_only() {
    let _lock = CONSENT_TEST_LOCK.blocking_lock();
    let home = test_home();
    let ancestor = home.parent().expect("the home folder has a parent");
    assert_file_only_write_scope(ancestor.join("x"));
}

#[cfg(unix)]
#[test]
fn consent_scope_write_root_file_stays_file_only() {
    let _lock = CONSENT_TEST_LOCK.blocking_lock();
    assert_file_only_write_scope(PathBuf::from("/x"));
}

#[cfg(unix)]
#[test]
fn consent_scope_write_root_level_folder_stays_file_only() {
    let _lock = CONSENT_TEST_LOCK.blocking_lock();
    assert_file_only_write_scope(aft_base::policy_path::policy_path(Path::new("/usr")).join("x"));
}

#[cfg(unix)]
#[test]
fn consent_scope_write_system_folder_stays_file_only() {
    let _lock = CONSENT_TEST_LOCK.blocking_lock();
    assert_file_only_write_scope(aft_base::policy_path::policy_path(Path::new("/etc/hosts")));
}

#[test]
fn consent_scope_nested_file_still_offers_directory() {
    // The root-alias scan limiter is process-wide; serialize with every
    // other consent test that can reach it.
    let _lock = CONSENT_TEST_LOCK.blocking_lock();
    // A probe that misses the 250 ms production deadline falls back to the
    // file alone; a slow Windows runner did that once. This test is about the
    // directory offer, not the deadline.
    let _probe_budget = DirectoryScopeProbeBudgetOverride::generous();
    let dir = fixture_dir();
    let parent = dir.path().join("nested/src");
    std::fs::create_dir_all(&parent).unwrap();
    let parent = aft_base::policy_path::policy_path(&parent);
    let scope = directory_scope(&AccessGrant {
        path: parent.join("lib.rs"),
        kind: GrantKind::File,
        operation: AccessOperation::Read,
    });
    assert_eq!(scope.path, parent);
    assert_eq!(scope.kind, GrantKind::Subtree);
    assert_eq!(scope.operation, AccessOperation::Read);
    assert_read_tree_scope_label(&scope_reason(&scope));
}

#[cfg(unix)]
#[test]
fn consent_scope_rejects_home_ancestors() {
    let home = Path::new("/srv/users/alice");
    for directory in ["/srv/users", "/srv/users/alice"] {
        assert!(
            !directory_scope_is_narrow(Path::new(directory), home, Path::new("/")),
            "{directory}"
        );
    }
}

#[test]
fn consent_scope_preserves_ordinary_system_name_prefixes() {
    #[cfg(unix)]
    let (home, root, ordinary, system) = (
        Path::new("/srv/users/alice"),
        Path::new("/"),
        vec!["/library/x", "/library/projects", "/libfoo/x"],
        vec!["/lib64/x", "/libx32/x"],
    );
    #[cfg(windows)]
    let (home, root, ordinary, system) = (
        Path::new(r"C:\Users\alice"),
        Path::new(r"C:\"),
        vec![r"C:\Program Files-backup\x", r"C:\PROGRAM FILES ARM\Vendor"],
        vec![r"C:\Program Files (x86)\x", r"C:\pRoGrAm FiLeS\x"],
    );
    for directory in ordinary {
        assert!(
            directory_scope_is_narrow(Path::new(directory), home, root),
            "ordinary folder must remain eligible: {directory}"
        );
    }
    for directory in system {
        assert!(
            !directory_scope_is_narrow(Path::new(directory), home, root),
            "system tree must stay file-only: {directory}"
        );
    }
}

#[test]
fn consent_scope_rejects_system_trees() {
    #[cfg(unix)]
    let (home, root, directories) = (
        Path::new("/srv/users/alice"),
        Path::new("/"),
        vec![
            "/usr/local",
            "/usr/local/share",
            "/etc/ssl",
            "/bin/tools",
            "/sbin/tools",
            "/lib/modules",
            "/lib32/modules",
            "/lib64/modules",
            "/libx32/modules",
            "/libexec/tools",
            "/opt/vendor",
            "/var/log",
            "/var/folders-other/user",
            "/System/Library",
            "/Library/Application Support",
            "/private/etc/ssl",
            "/private/var/db",
        ],
    );
    #[cfg(windows)]
    let (home, root, directories) = (
        Path::new(r"C:\Users\alice"),
        Path::new(r"C:\"),
        vec![
            r"C:\Windows\System32",
            r"C:\wInDoWs\Temp",
            r"C:\Program Files\Vendor",
            r"C:\Program Files (x86)\Vendor",
            r"C:\PROGRAM FILES (X86)\Vendor",
        ],
    );
    for directory in directories {
        assert!(
            !directory_scope_is_narrow(Path::new(directory), home, root),
            "system tree must stay file-only: {directory}"
        );
    }
    #[cfg(unix)]
    let ordinary = [
        "/srv/projects/src",
        "/usr-local/project",
        "/opt-project/src",
        "/var/folders/ab/user/T",
        "/private/var/folders/ab/user/T",
    ];
    #[cfg(windows)]
    let ordinary = [r"C:\Users\alice\Work\src", r"C:\Windows-project\src"];
    for directory in ordinary {
        assert!(
            directory_scope_is_narrow(Path::new(directory), home, root),
            "{directory}"
        );
    }
}

#[cfg(unix)]
#[test]
fn consent_scope_rejects_volume_boundaries() {
    let home = Path::new("/srv/users/alice");
    let volume = Path::new("/mnt/data");
    for directory in ["/mnt/data", "/mnt/data/etc"] {
        assert!(
            !directory_scope_is_narrow(Path::new(directory), home, volume),
            "{directory}"
        );
    }
    assert!(directory_scope_is_narrow(
        Path::new("/mnt/data/crates/src"),
        home,
        volume
    ));
}

#[cfg(windows)]
#[test]
fn consent_scope_rejects_drive_and_unc_volume_boundaries() {
    for (root, home) in [
        (r"C:\", r"C:\Users\alice"),
        (r"\\server\share\", r"\\server\share\Users\alice"),
    ] {
        let root = Path::new(root);
        let home = Path::new(home);
        for directory in [
            root.to_path_buf(),
            root.join("etc"),
            home.to_path_buf(),
            home.parent().unwrap().to_path_buf(),
        ] {
            assert!(
                !directory_scope_is_narrow(&directory, home, root),
                "{}",
                directory.display()
            );
        }
        assert!(directory_scope_is_narrow(
            &root.join("crates/src"),
            home,
            root
        ));
    }
}

#[cfg(unix)]
#[test]
fn consent_scope_four_concurrent_cards_share_directory_probe() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    let _lock = CONSENT_TEST_LOCK.blocking_lock();
    let f = fixture(FakeCingulate::up());
    let barrier = Arc::new(std::sync::Barrier::new(4));
    let probes = Arc::new(AtomicUsize::new(0));
    let threads = ["generate.py", "qr.json", "responder.json", "README.md"].map(|name| {
        let grant = AccessGrant {
            path: f.head_root.join(name),
            kind: GrantKind::File,
            operation: AccessOperation::Read,
        };
        let barrier = Arc::clone(&barrier);
        let probes = Arc::clone(&probes);
        std::thread::spawn(move || {
            barrier.wait();
            let scope = directory_scope_with(&grant, move |directory, root| {
                if directory.ancestors().last() == Some(root) {
                    probes.fetch_add(1, Ordering::SeqCst);
                    // Keep the first probe open while sibling requests arrive.
                    std::thread::sleep(Duration::from_millis(75));
                }
                Some(false)
            });
            (grant, scope)
        })
    });
    let db = f.ctx.db().unwrap();
    for thread in threads {
        let (grant, scope) = thread.join().unwrap();
        let Prep::Ask(prep) = prepare(
            &db,
            &f.ctx,
            &f.worker,
            "read",
            &json!({"path": grant.path}),
            &grant,
            &scope,
            None,
            false,
        )
        .unwrap() else {
            panic!("expected a read card");
        };
        assert_eq!(
            prep.request["pattern"],
            json!(folder_pattern(&f.head_root))
        );
        assert_read_tree_scope_label(prep.request["reason"].as_str().unwrap());
    }
    assert_eq!(
        probes.load(Ordering::SeqCst),
        1,
        "all four cards share one probe"
    );
}

#[cfg(unix)]
#[test]
fn consent_scope_sibling_card_reuses_memoized_probe() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    let _lock = CONSENT_TEST_LOCK.blocking_lock();
    // Test memo reuse without requiring the first filesystem probe to meet the production deadline.
    let _probe_budget = DirectoryScopeProbeBudgetOverride::generous();
    let dir = fixture_dir();
    let parent = aft_base::policy_path::policy_path(&dir.path().join("nested"));
    std::fs::create_dir_all(&parent).unwrap();
    let probes = Arc::new(AtomicUsize::new(0));
    let mut previous_count = 0;
    for name in ["first.txt", "sibling.txt"] {
        let counter = Arc::clone(&probes);
        let scope = directory_scope_with(
            &AccessGrant {
                path: parent.join(name),
                kind: GrantKind::File,
                operation: AccessOperation::Read,
            },
            move |_, _| {
                counter.fetch_add(1, Ordering::SeqCst);
                Some(false)
            },
        );
        assert_eq!(scope.path, parent);
        assert_eq!(scope.kind, GrantKind::Subtree);
        let count = probes.load(Ordering::SeqCst);
        if previous_count > 0 {
            assert_eq!(
                count, previous_count,
                "sibling must reuse the directory answer"
            );
        }
        previous_count = count;
    }
    assert!(previous_count > 0, "the initial card must probe");
}

#[cfg(unix)]
#[test]
fn consent_scope_unknown_alias_answer_is_not_memoized() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    let _lock = CONSENT_TEST_LOCK.blocking_lock();
    let dir = fixture_dir();
    let parent = aft_base::policy_path::policy_path(&dir.path().join("nested"));
    std::fs::create_dir_all(&parent).unwrap();
    let probes = Arc::new(AtomicUsize::new(0));
    let (_, lines) = aft_engine::logging::capture_log_lines(|| {
        for name in ["first.txt", "sibling.txt"] {
            let grant = AccessGrant {
                path: parent.join(name),
                kind: GrantKind::File,
                operation: AccessOperation::Read,
            };
            let counter = Arc::clone(&probes);
            assert_eq!(
                directory_scope_with(&grant, move |_, _| {
                    counter.fetch_add(1, Ordering::SeqCst);
                    None
                }),
                grant
            );
        }
    });
    assert_eq!(
        probes.load(Ordering::SeqCst),
        2,
        "unknown answers must be retried"
    );
    assert_eq!(lines.len(), 1, "{lines:?}");
    assert!(
        lines.iter().all(|line| line.starts_with("WARN ")),
        "{lines:?}"
    );
}

#[test]
fn consent_scope_vanished_directory_is_info_once_even_after_memo_pruning() {
    let _lock = CONSENT_TEST_LOCK.blocking_lock();
    let _probe_budget = DirectoryScopeProbeBudgetOverride::generous();
    let dir = fixture_dir();
    let parent = dir.path().join("removed-scratch");
    let grant = AccessGrant {
        path: parent.join("first.txt"),
        kind: GrantKind::File,
        operation: AccessOperation::Read,
    };
    let mut sibling = grant.clone();
    sibling.path.set_file_name("second.txt");
    let mut other = grant.clone();
    other.path = dir.path().join("another-removed-scratch/first.txt");

    // Check the real missing-directory result without racing the probe deadline.
    let answer = probe_directory_scope_at_home(&parent, dir.path(), |_, _| unreachable!());
    let missing_probe = |_: &Path, _| answer;
    let (_, lines) = aft_engine::logging::capture_log_lines(|| {
        assert_eq!(directory_scope_with_probe(&grant, missing_probe), grant);
        let mut state = DIRECTORY_SCOPE_PROBES.lock().unwrap();
        state.last_pruned = Some(Instant::now() - DIRECTORY_SCOPE_MEMO_TTL);
        drop(state);
        assert_eq!(directory_scope_with_probe(&sibling, missing_probe), sibling);
        assert_eq!(directory_scope_with_probe(&other, missing_probe), other);
    });
    assert_eq!(lines.len(), 2, "{lines:?}");
    assert!(
        lines
            .iter()
            .all(|line| line.starts_with("INFO ") && line.contains("directory does not exist")),
        "{lines:?}"
    );
    assert!(lines[0].contains("removed-scratch:"), "{lines:?}");
    assert!(lines[1].contains("another-removed-scratch:"), "{lines:?}");
    let (_, lines) = aft_engine::logging::capture_log_lines(|| {
        log_directory_scope_fallback(&parent, "home identity unknown");
        log_directory_scope_fallback(&parent, "directory probe timed out");
    });
    assert_eq!(lines.len(), 2);
    assert!(
        lines.iter().all(|line| line.starts_with("WARN ")),
        "{lines:?}"
    );

    let mut probes = DirectoryScopeProbes::default();
    assert!(probes.note_fallback(&parent, "home identity unknown"));
    assert!(!probes.note_fallback(&parent, "home identity unknown"));
    probes.logged.insert(
        (parent.clone(), "home identity unknown"),
        Instant::now() - DIRECTORY_SCOPE_MEMO_TTL,
    );
    assert!(probes.note_fallback(&parent, "home identity unknown"));
    for index in 0..DIRECTORY_SCOPE_MISSING_LOG_CAP {
        assert!(probes.note_fallback(&parent.join(index.to_string()), "directory does not exist"));
        assert_eq!(probes.missing_logged.len(), index + 1);
    }
    assert!(!probes.note_fallback(&parent.join("0"), "directory does not exist"));
    assert_eq!(probes.missing_logged.len(), DIRECTORY_SCOPE_MISSING_LOG_CAP);
    assert!(probes.note_fallback(&parent.join("next"), "directory does not exist"));
    assert_eq!(
        probes.missing_logged.len(),
        1,
        "a new scope clears the full set"
    );
    assert!(probes.note_fallback(&parent.join("0"), "directory does not exist"));
    assert_eq!(
        probes.missing_logged.len(),
        2,
        "an older scope may log again"
    );
}

#[cfg(unix)]
#[test]
fn consent_scope_memo_expires_and_unsafe_answers_keep_each_file() {
    let _lock = CONSENT_TEST_LOCK.blocking_lock();
    let dir = fixture_dir();
    let parent = aft_base::policy_path::policy_path(&dir.path().join("nested"));
    std::fs::create_dir_all(&parent).unwrap();
    let grant = AccessGrant {
        path: parent.join("first.txt"),
        kind: GrantKind::File,
        operation: AccessOperation::Read,
    };
    assert_eq!(
        directory_scope_with(&grant, |_, _| Some(false)).kind,
        GrantKind::Subtree
    );
    let probe = Arc::clone(&DIRECTORY_SCOPE_PROBES.lock().unwrap().probes[&parent]);
    probe.answer.lock().unwrap().as_mut().unwrap().0 -= DIRECTORY_SCOPE_MEMO_TTL;
    let sibling = AccessGrant {
        path: parent.join("sibling.txt"),
        ..grant
    };
    assert_eq!(
        directory_scope_with(&sibling, |_, _| Some(true)),
        sibling,
        "an expired safe answer must not hide a newly unsafe alias"
    );
    let other = AccessGrant {
        path: parent.join("other.txt"),
        ..sibling
    };
    assert_eq!(
        directory_scope_with(&other, |_, _| panic!("unsafe answer should be memoized")),
        other,
        "a memoized file-only answer must keep the current caller's file"
    );
}

#[cfg(unix)]
#[test]
fn consent_scope_waits_for_other_directory_probe_permit() {
    let _lock = CONSENT_TEST_LOCK.blocking_lock();
    let _probe_budget = DirectoryScopeProbeBudgetOverride::generous();
    let dir = fixture_dir();
    let parent = aft_base::policy_path::policy_path(&dir.path().join("nested"));
    std::fs::create_dir_all(&parent).unwrap();
    let permit = DIRECTORY_SCOPE_PROBE_LIMITER.try_acquire().unwrap();
    let release = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(75));
        drop(permit);
    });
    let scope = directory_scope_with(
        &AccessGrant {
            path: parent.join("file.txt"),
            kind: GrantKind::File,
            operation: AccessOperation::Read,
        },
        |_, _| Some(false),
    );
    release.join().unwrap();
    assert_eq!(scope.path, parent);
    assert_eq!(scope.kind, GrantKind::Subtree);
}

#[cfg(unix)]
#[tokio::test]
async fn consent_scope_timed_out_probe_is_not_memoized() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    let _lock = CONSENT_TEST_LOCK.lock().await;
    assert_eq!(directory_scope_probe_budget(), Duration::from_millis(250));
    let dir = fixture_dir();
    let parent = aft_base::policy_path::policy_path(&dir.path().join("nested"));
    std::fs::create_dir_all(&parent).unwrap();
    let grant = AccessGrant {
        path: parent.join("first.txt"),
        kind: GrantKind::File,
        operation: AccessOperation::Read,
    };
    let probes = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&probes);
    // Stall the filesystem helper before its checks, not the alias callback.
    let gate = crate::bounded_io::stall_running_helper(&parent);
    let scope = directory_scope_with(&grant, move |_, _| {
        counter.fetch_add(1, Ordering::SeqCst);
        Some(false)
    });
    gate.reached
        .recv_timeout(Duration::from_secs(30))
        .expect("the filesystem helper started before the scope deadline");
    assert_eq!(scope, grant, "stalled probes must fail closed");
    assert_eq!(probes.load(Ordering::SeqCst), 0);
    drop(gate);
    wait_for_scope_probe_idle().await;
    let count_before = probes.load(Ordering::SeqCst);
    assert!(count_before > 0, "the late helper reached the alias check");
    // The retry checks memoization, not helper scheduling or filesystem speed.
    let _probe_budget = DirectoryScopeProbeBudgetOverride::generous();
    let counter = Arc::clone(&probes);
    let sibling = AccessGrant {
        path: parent.join("sibling.txt"),
        ..grant
    };
    let scope = directory_scope_with(&sibling, move |_, _| {
        counter.fetch_add(1, Ordering::SeqCst);
        Some(false)
    });
    assert_eq!(scope.kind, GrantKind::Subtree);
    assert!(
        probes.load(Ordering::SeqCst) > count_before,
        "timeout must not be memoized, even when its helper later succeeds"
    );
}

#[cfg(unix)]
#[test]
fn consent_stalled_root_alias_scan_is_single_flight_and_fails_closed() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::mpsc;

    let _lock = CONSENT_TEST_LOCK.blocking_lock();
    let dir = fixture_dir();
    let parent = dir.path().join("nested/src");
    std::fs::create_dir_all(&parent).unwrap();
    let grant = AccessGrant {
        path: parent.join("lib.rs"),
        kind: GrantKind::File,
        operation: AccessOperation::Read,
    };

    let limiter = Arc::new(ScopeProbeLimiter::new());
    let scan_count = Arc::new(AtomicUsize::new(0));
    let check_count = Arc::new(AtomicUsize::new(0));
    let (started_tx, started_rx) = mpsc::sync_channel(1);
    let (release_tx, release_rx) = mpsc::sync_channel(1);
    let release_rx = Arc::new(std::sync::Mutex::new(release_rx));
    let root_alias_check: Arc<dyn Fn(&Path, &Path) -> Option<bool> + Send + Sync> = {
        let limiter = Arc::clone(&limiter);
        let scan_count = Arc::clone(&scan_count);
        let check_count = Arc::clone(&check_count);
        Arc::new(move |_, _| {
            let first_check = check_count.fetch_add(1, Ordering::SeqCst) == 0;
            let scan_count = Arc::clone(&scan_count);
            let started = started_tx.clone();
            let release = Arc::clone(&release_rx);
            let result = Arc::clone(&limiter).scan(move || {
                if scan_count.fetch_add(1, Ordering::SeqCst) == 0 {
                    let _ = started.send(());
                    let _ = release.lock().unwrap().recv();
                }
                Some(false)
            });
            // The first probe outlives its caller's deadline and keeps the
            // whole-probe slot until its helper returns. Keep that helper busy
            // a little past the alias scan, as a slow machine would, so the
            // recovery check below must wait for the slot instead of racing it.
            if first_check {
                std::thread::sleep(Duration::from_millis(100));
            }
            result
        })
    };

    let first_check = Arc::clone(&root_alias_check);
    let started_at = Instant::now();
    let first = directory_scope_with(&grant, move |directory, root| first_check(directory, root));
    started_rx
        .recv_timeout(Duration::from_secs(30))
        .expect("the dedicated root-alias helper started");
    assert_eq!(first, grant);
    assert!(started_at.elapsed() < Duration::from_secs(1));

    let fanout_started = Instant::now();
    let asks = (0..16)
        .map(|_| {
            let grant = grant.clone();
            let check = Arc::clone(&root_alias_check);
            std::thread::spawn(move || {
                directory_scope_with(&grant, move |directory, root| check(directory, root))
            })
        })
        .collect::<Vec<_>>();
    for ask in asks {
        assert_eq!(ask.join().unwrap(), grant);
    }
    assert!(fanout_started.elapsed() < Duration::from_secs(1));

    let unrelated = aft_base::bounded_io::run(
        &parent,
        Some(Instant::now() + Duration::from_secs(1)),
        |_| Ok(17),
    )
    .expect("a stalled optional scan leaves the shared helper pool available");
    assert_eq!(unrelated, 17);

    release_tx.send(()).unwrap();
    let release_deadline = Instant::now() + Duration::from_secs(30);
    while limiter.in_flight.load(Ordering::Acquire) {
        assert!(
            Instant::now() < release_deadline,
            "stalled scan did not finish"
        );
        std::thread::yield_now();
    }
    // The alias scan finishing does not end the first probe: its helper still
    // holds the process-wide probe slot until it returns. Wait for that helper
    // so the recovery check starts with its full filesystem-probe budget.
    while DIRECTORY_SCOPE_PROBE_LIMITER
        .in_flight
        .load(Ordering::Acquire)
    {
        assert!(
            Instant::now() < release_deadline,
            "the timed-out probe did not return its slot"
        );
        std::thread::yield_now();
    }

    let next_check = Arc::clone(&root_alias_check);
    let next = directory_scope_with(&grant, move |directory, root| next_check(directory, root));
    assert_eq!(next.kind, GrantKind::Subtree);
    assert!(scan_count.load(Ordering::SeqCst) >= 2);
}

#[cfg(unix)]
#[test]
fn consent_scope_rejects_canonical_root_alias() {
    // The root-alias scan limiter is process-wide; serialize with every
    // other consent test that can reach it.
    let _lock = CONSENT_TEST_LOCK.blocking_lock();
    let dir = fixture_dir();
    let root = dir.path().join("root");
    let target = root.join("private/etc");
    std::fs::create_dir_all(&target).unwrap();
    std::os::unix::fs::symlink(&target, root.join("etc")).unwrap();
    std::os::unix::fs::symlink(root.join("missing"), root.join("unavailable")).unwrap();
    let target = aft_base::policy_path::policy_path(&target);
    assert_eq!(directory_is_root_alias(&target, &root), Some(true));
    assert_eq!(
        directory_is_root_alias(&root.join("private/other"), &root),
        Some(false)
    );
}

#[cfg(unix)]
#[test]
fn consent_scope_rejects_physical_directory_aliases() {
    let dir = fixture_dir();
    let volume = dir.path().join("volume");
    let home = volume.join("users/alice");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::create_dir_all(volume.join("etc")).unwrap();
    for (name, target) in [
        ("volume-alias", volume.as_path()),
        ("home-alias", home.as_path()),
        ("ancestor-alias", home.parent().unwrap()),
    ] {
        let alias = dir.path().join(name);
        std::os::unix::fs::symlink(target, &alias).unwrap();
        assert_eq!(
            directory_is_protected_alias(&alias, &home, &volume),
            Some(true),
            "{name}"
        );
    }
    assert_eq!(
        directory_is_protected_alias(&dir.path().join("volume-alias/etc"), &home, &volume),
        Some(true)
    );
    let nested = volume.join("crates/src");
    std::fs::create_dir_all(&nested).unwrap();
    assert_eq!(
        directory_is_protected_alias(&nested, &home, &volume),
        Some(false)
    );
}

#[cfg(unix)]
#[tokio::test]
async fn consent_scope_old_root_card_is_refused() {
    let _lock = CONSENT_TEST_LOCK.lock().await;
    let f = fixture(FakeCingulate::up());
    let db = f.ctx.db().unwrap();
    let grant = AccessGrant {
        path: PathBuf::from("/x"),
        kind: GrantKind::File,
        operation: AccessOperation::Read,
    };
    let Prep::Ask(mut prep) = prepare(
        &db,
        &f.ctx,
        &f.worker,
        "read",
        &json!({"path":"/x"}),
        &grant,
        &grant,
        None,
        false,
    )
    .unwrap() else {
        panic!("expected a file-only scope card");
    };
    assert_eq!(prep.request["pattern"], "/x");
    assert_eq!(prep.request["reason"], "Covers reading this file only.");
    prep.request["pattern"] = json!("/**");
    assert_eq!(advertised_scope(&prep), None);
}

#[cfg(unix)]
#[tokio::test]
async fn consent_scope_reconstruction_checks_kind_and_operation() {
    let _lock = CONSENT_TEST_LOCK.lock().await;
    let f = fixture(FakeCingulate::up());
    let target = f.head_root.join("shared.txt");
    let grant = AccessGrant {
        path: target.clone(),
        kind: GrantKind::File,
        operation: AccessOperation::Read,
    };
    let directory = AccessGrant {
        path: f.head_root.clone(),
        kind: GrantKind::Subtree,
        operation: AccessOperation::Read,
    };
    let Prep::Ask(prep) = prepare(
        &f.ctx.db().unwrap(),
        &f.ctx,
        &f.worker,
        "read",
        &json!({"path": target}),
        &grant,
        &directory,
        None,
        false,
    )
    .unwrap() else {
        panic!("expected a directory scope card");
    };
    assert_eq!(advertised_scope(&prep), Some(directory.clone()));
    let mut mismatched = prep.clone();
    mismatched.request["kind"] = json!("command");
    assert_eq!(advertised_scope(&mismatched), None);
    let mut mismatched = prep.clone();
    mismatched.request["operation"] = json!("write");
    assert_eq!(advertised_scope(&mismatched), None);
    // A write file card may advertise its directory too, and settling it
    // stores a write directory grant, never a read one.
    let mut write = prep.clone();
    let Permission::File(ref mut grant) = write.grant else {
        panic!("file card")
    };
    grant.operation = AccessOperation::Write;
    write.request["operation"] = json!("write");
    assert_eq!(
        advertised_scope(&write),
        Some(AccessGrant {
            operation: AccessOperation::Write,
            ..directory
        })
    );
    let mut mismatched = prep;
    let Permission::File(ref mut grant) = mismatched.grant else {
        panic!("file card")
    };
    grant.kind = GrantKind::Subtree;
    assert_eq!(advertised_scope(&mismatched), None);
}

#[tokio::test]
async fn consent_floor_path_is_denied_without_asking() {
    let _lock = CONSENT_TEST_LOCK.lock().await;
    let f = fixture(FakeCingulate::up());
    let secret = f.worker.project_root.join("secret.txt");
    std::fs::write(&secret, "credential").unwrap();
    f.ctx
        .update_config(|config| config.sandbox.read_deny.push(secret.clone()));
    // A standing grant on the worker's scope cannot override the read_deny
    // floor: the path stays denied even when a grant covers it.
    {
        let db = f.ctx.db().unwrap();
        aft_engine::db::access_grants::insert(
            &db.lock().unwrap(),
            &access_grants::scope_key(&f.worker),
            &AccessGrant {
                path: secret.clone(),
                kind: GrantKind::File,
                operation: AccessOperation::Read,
            },
        )
        .unwrap();
    }
    let reply = f.read(&f.worker, &secret, 7).await;
    assert_eq!(code(&reply), "denied_floor", "{reply}");
    assert!(!text(&reply).contains("credential"));
    assert!(f.fake.calls("consent.request").is_empty());
}
