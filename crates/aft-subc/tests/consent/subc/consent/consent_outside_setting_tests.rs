//! Whole tool calls of a main agent without a stored mode: which of them put a
//! card in front of the person under each `file_access.outside_project`.
use super::*;
use aft_base::config::OutsideProject;

#[path = "ask_to_change_tests.rs"]
mod ask_to_change_tests;

fn unstored_head() -> Fixture {
    let f = fixture(FakeCingulate::up());
    let removed = f
        .ctx
        .db()
        .unwrap()
        .lock()
        .unwrap()
        .execute("DELETE FROM access_modes", [])
        .unwrap();
    assert_eq!(removed, 1, "the fixture stores a mode for its head");
    f
}

/// The refusal's code: a runner's reply has no structured content.
fn refusal(reply: &Value) -> &str {
    assert_eq!(reply["isError"], true, "{reply}");
    reply["errorCode"].as_str().unwrap_or_else(|| code(reply))
}

/// The cards filed so far. A retry of the same call sends its card again under
/// the same key, and the person still sees one.
fn cards(f: &Fixture) -> Vec<Value> {
    let mut seen = std::collections::HashSet::new();
    let mut cards = f.fake.calls("consent.request");
    cards.retain(|card| seen.insert(card["call_key"].as_str().unwrap().to_owned()));
    cards
}

fn set_outside(f: &Fixture, setting: OutsideProject) {
    f.ctx
        .update_config(|config| config.file_access.outside_project = setting);
}

#[tokio::test]
async fn open_head_session_gets_the_card_as_soon_as_the_setting_is_ask() {
    let _lock = CONSENT_TEST_LOCK.lock().await;
    let f = unstored_head();
    set_hold_budget_for_test(Some(Duration::from_millis(300)));
    let target = f.dir.path().join("elsewhere.txt");
    set_outside(&f, OutsideProject::Allow);
    let allowed = f.read(&f.head, &target, 1).await;
    assert!(text(&allowed).contains("unheld contents"), "{allowed}");
    assert!(f.fake.calls("consent.request").is_empty());

    set_outside(&f, OutsideProject::Ask);
    let pending = f.read(&f.head, &target, 2).await;
    assert_eq!(code(&pending), "access_pending", "{pending}");
    let requests = f.fake.calls("consent.request");
    assert_eq!(requests.len(), 1);
    f.fake.answer(
        requests[0]["call_key"].as_str().unwrap(),
        json!({"state":"settled","outcome":"allow_once","answered_by":"user"}),
    );
    let reply = f.settled_read(&f.head, &target, 3).await;
    assert!(text(&reply).contains("unheld contents"), "{reply}");

    set_outside(&f, OutsideProject::Refuse);
    let refused = f.read(&f.head, &target, 4).await;
    assert_eq!(refusal(&refused), "path_outside_root", "{refused}");
    assert_eq!(cards(&f).len(), 1);
}

/// Nobody can answer for these calls. They must end at once with the refusal
/// they have today, without a card and without waiting for its time limit.
#[tokio::test]
async fn head_calls_without_anybody_to_answer_refuse_without_a_card() {
    let _lock = CONSENT_TEST_LOCK.lock().await;
    let f = unstored_head();
    set_hold_budget_for_test(Some(Duration::from_secs(600)));
    set_outside(&f, OutsideProject::Ask);
    let target = f.dir.path().join("elsewhere.txt");
    let route = |change: &dyn Fn(&mut RouteIdentityData)| {
        let mut route = identity(&f.head_root, Some(stamp("head", "head", None)));
        change(Arc::get_mut(&mut route.0).unwrap());
        route
    };
    let carrier = |data: &mut RouteIdentityData, name: &str| {
        let AuthenticatedPrincipal::RouteBind { principal_id, .. } = &mut data.spawn_principal
        else {
            panic!("the fixture binds a route")
        };
        *principal_id = Some(name.into());
    };
    let flow = route(&|data| {
        data.scope.as_mut().unwrap().attributes.flow_id = Some("flow".into());
        carrier(data, "reserved:plexus");
    });
    let unknown_carrier = route(&|data| carrier(data, "reserved:plexus"));
    let rich_ui = route(&|data| {
        data.role = tool_provider::RouteRole::Legacy;
        carrier(data, "reserved:occipital");
    });
    let no_scope = route(&|data| data.scope = None);
    let started = Instant::now();
    for (index, route) in [flow, unknown_carrier, rich_ui, no_scope]
        .iter()
        .enumerate()
    {
        let reply = f.read(route, &target, 10 + index as u64).await;
        assert_eq!(refusal(&reply), "path_outside_root", "{index}: {reply}");
        assert!(!reply.to_string().contains("unheld contents"), "{reply}");
    }
    assert!(started.elapsed() < Duration::from_secs(60));
    assert!(f.fake.calls("consent.request").is_empty());
}

#[cfg(unix)]
#[tokio::test]
async fn head_bash_folder_question_follows_the_setting() {
    let _lock = CONSENT_TEST_LOCK.lock().await;
    let _transport = TestTransportGuard::lock().await;
    let f = unstored_head();
    f.ctx.update_config(|config| {
        config.sandbox.profile.head = crate::config::SandboxMode::Off;
        config.bash_permissions = true;
    });
    let input = f.dir.path().join("elsewhere.txt");
    let command = json!({"command": format!("cd . < '{}'", input.display())});
    let run = |corr| {
        f.checkout_tool(&f.head, "bash", command.clone(), corr, |req, ctx| {
            crate::commands::bash::handle(&req, ctx)
        })
    };
    for (corr, setting, refusal) in [
        (1, OutsideProject::Allow, None),
        (2, OutsideProject::Ask, Some("permission_required")),
        (3, OutsideProject::Refuse, Some("path_outside_root")),
        (4, OutsideProject::AskToChange, Some("permission_required")),
    ] {
        set_outside(&f, setting);
        let reply = run(corr).await;
        match refusal {
            None => assert_ne!(reply["isError"], true, "{reply}"),
            Some(refusal) => {
                assert_eq!(self::refusal(&reply), refusal, "{setting:?}: {reply}");
            }
        }
    }
    // Without the shell permission check, AFT doesn't look for paths in a
    // command that stays in its sandbox: the sandbox is the limit.
    f.ctx
        .update_config(|config| config.bash_permissions = false);
    let reply = run(5).await;
    assert_ne!(reply["isError"], true, "{reply}");
}

/// The refusal of a hand-over sends the head to the permission card. Its
/// folder answer must cover the folder of the file, for reading and for
/// writing, and make the same launch work.
#[tokio::test]
async fn folder_answer_on_the_heads_card_lets_it_hand_the_folder_over() {
    let _lock = CONSENT_TEST_LOCK.lock().await;
    let f = unstored_head();
    set_hold_budget_for_test(Some(Duration::from_millis(300)));
    set_outside(&f, OutsideProject::Ask);
    let base = aft_base::policy_path::policy_path(f.dir.path());
    let launch = |folder: &Path, mode: &str| {
        remote_policy::catalog(
            json!({"preset":"worker","params":{"allow_paths":[{"path":folder,"mode":mode}]}}),
            &f.worker,
            &f.ctx,
        )
    };
    let answered_cards = |count: usize| {
        let filed = cards(&f);
        let card = filed.last().unwrap().clone();
        assert_eq!(filed.len(), count);
        f.fake.answer(
            card["call_key"].as_str().unwrap(),
            json!({"state":"settled","outcome":"allow_scope","answered_by":"user"}),
        );
        card
    };
    let mut corr = 0;
    for (index, mode) in ["read", "write"].into_iter().enumerate() {
        let folder = base.join(format!("folder-{mode}"));
        std::fs::create_dir_all(folder.join("below")).unwrap();
        let mut count = index * 2;
        // The card for a file offers the folder that holds it, not one above:
        // a file further down opens only its own subfolder.
        for (file, launches) in [
            (folder.join("below/file.txt"), false),
            (folder.join("file.txt"), true),
        ] {
            std::fs::write(&file, "before").unwrap();
            assert!(launch(&folder, mode).is_err());
            corr += 10;
            let (tool, arguments) = if mode == "read" {
                ("read", json!({"path": file}))
            } else {
                ("write", json!({"path": file, "content": "after"}))
            };
            let pending = f
                .checkout_tool(&f.head, tool, arguments.clone(), corr, scope_dispatch)
                .await;
            assert_eq!(code(&pending), "access_pending", "{pending}");
            count += 1;
            let card = answered_cards(count);
            assert_eq!(card["pattern"], folder_pattern(file.parent().unwrap()));
            assert_eq!(card["operation"], mode);
            let mut reply = f
                .checkout_tool(&f.head, tool, arguments.clone(), corr + 1, scope_dispatch)
                .await;
            for retry in 2..9 {
                if code(&reply) != "access_retry" && code(&reply) != "access_pending" {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
                reply = f
                    .checkout_tool(
                        &f.head,
                        tool,
                        arguments.clone(),
                        corr + retry,
                        scope_dispatch,
                    )
                    .await;
            }
            assert_ne!(reply["isError"], true, "{reply}");
            assert_eq!(launch(&folder, mode).is_ok(), launches, "{mode} {file:?}");
        }
        // Each worker scope keeps the folders of its first launch.
        f.ctx
            .db()
            .unwrap()
            .lock()
            .unwrap()
            .execute_batch("DELETE FROM access_materialized; DELETE FROM access_launch_params; DELETE FROM access_grants WHERE scope_ref='worker';")
            .unwrap();
    }
}

/// Make `root` a repository with one file and add a worktree outside it.
fn add_linked_worktree(f: &Fixture, root: &Path) -> PathBuf {
    let linked = aft_base::policy_path::policy_path(f.dir.path()).join("linked");
    let git = |args: &[&str]| {
        let output = crate::git_test_support::git_command()
            .args([
                "-c",
                "user.name=AFT test",
                "-c",
                "user.email=test@example.invalid",
            ])
            .args(args)
            .current_dir(root)
            .output()
            .expect("git runs");
        assert!(output.status.success(), "git {args:?}: {output:?}");
    };
    std::fs::write(root.join("lib.rs"), "fn fixture() {}\n").unwrap();
    git(&["init", "-q"]);
    git(&["add", "lib.rs"]);
    git(&["commit", "-qm", "fixture"]);
    git(&[
        "worktree",
        "add",
        "-q",
        "--detach",
        linked.to_str().unwrap(),
    ]);
    linked
}

/// A build in another checkout of the head's repository that copies a file
/// back writes outside the project. That is the person's to allow.
#[cfg(unix)]
#[tokio::test]
async fn return_paths_in_a_linked_worktree_ask_the_person() {
    let _lock = CONSENT_TEST_LOCK.lock().await;
    let _transport = TestTransportGuard::lock().await;
    let f = unstored_head();
    set_hold_budget_for_test(Some(Duration::from_millis(300)));
    f.ctx
        .update_config(|config| config.remote_exec.enabled = true);
    let linked = add_linked_worktree(&f, &f.head_root);
    let run = |corr| {
        let arguments = json!({"command":"make report","runon":"linux","workdir":linked,
            "return_paths":["report.txt"]});
        f.checkout_tool(&f.head, "bash", arguments, corr, |req, ctx| {
            crate::commands::bash::handle(&req, ctx)
        })
    };
    set_outside(&f, OutsideProject::Refuse);
    let refused = run(1).await;
    assert_eq!(refusal(&refused), "return_paths_refused", "{refused}");
    assert!(cards(&f).is_empty());

    set_outside(&f, OutsideProject::Ask);
    let pending = run(2).await;
    assert_eq!(code(&pending), "access_pending", "{pending}");
    let filed = cards(&f);
    assert_eq!(filed.len(), 1);
    assert_eq!(filed[0]["operation"], "write", "{filed:?}");
    let target = linked.join("report.txt");
    assert!(
        filed[0].to_string().contains(target.to_str().unwrap()),
        "{filed:?}"
    );
    f.fake.answer(
        filed[0]["call_key"].as_str().unwrap(),
        json!({"state":"settled","outcome":"allow_once","answered_by":"user"}),
    );
    let mut reply = run(3).await;
    for corr in 4..12 {
        if code(&reply) != "access_retry" && code(&reply) != "access_pending" {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
        reply = run(corr).await;
    }
    // The approved call gets as far as the build service, which is missing.
    assert_eq!(refusal(&reply), "remote_unavailable", "{reply}");
    assert_eq!(cards(&f).len(), 1);
}

/// The card also comes when only the disk tells that the folder is outside: it
/// is named through a link in the project, or from the home folder.
#[cfg(unix)]
#[tokio::test]
async fn return_paths_ask_the_person_for_every_spelling_of_the_folder() {
    let _lock = CONSENT_TEST_LOCK.lock().await;
    let _transport = TestTransportGuard::lock().await;
    let f = unstored_head();
    set_hold_budget_for_test(Some(Duration::from_millis(300)));
    f.ctx
        .update_config(|config| config.remote_exec.enabled = true);
    set_outside(&f, OutsideProject::Ask);
    let linked = add_linked_worktree(&f, &f.head_root);
    std::os::unix::fs::symlink(&linked, f.head_root.join("other")).unwrap();
    let home = PathBuf::from(std::env::var_os("HOME").unwrap());
    let up = "../".repeat(home.components().count() - 1);
    let from_home = format!("~/{up}{}", linked.strip_prefix("/").unwrap().display());
    for (index, workdir) in ["other", from_home.as_str()].into_iter().enumerate() {
        let file = format!("report-{index}.txt");
        let arguments = json!({"command":"make report","runon":"linux","workdir":workdir,
            "return_paths":[file]});
        let reply = f
            .checkout_tool(&f.head, "bash", arguments, 1 + index as u64, |req, ctx| {
                crate::commands::bash::handle(&req, ctx)
            })
            .await;
        assert_eq!(code(&reply), "access_pending", "{workdir}: {reply}");
        let filed = cards(&f);
        assert_eq!(filed.len(), index + 1, "{workdir}");
        assert!(filed[index].to_string().contains(&file), "{filed:?}");
    }
}

/// Some tools finish on a thread of their own. They must know the head's other
/// checkouts as the plain tools do, and still ask about any other folder.
#[tokio::test]
async fn tools_that_finish_later_read_the_heads_other_checkouts_unasked() {
    let _lock = CONSENT_TEST_LOCK.lock().await;
    let f = unstored_head();
    set_hold_budget_for_test(Some(Duration::from_millis(300)));
    set_outside(&f, OutsideProject::Ask);
    // `inspect` refuses a session whose harness it doesn't know.
    f.ctx.set_harness(aft_engine::harness::Harness::Runner);
    let root = f.worker.project_root.clone();
    let linked = add_linked_worktree(&f, &root);
    let mut head = identity(&root, Some(stamp("head", "head", None)));
    Arc::get_mut(&mut head.0).unwrap().session = "linked-head".into();
    let inspect = |path: PathBuf, corr| {
        f.send_tool(
            &head,
            "inspect",
            json!({"scope": path, "sections": ["todos"]}),
            corr,
            |req, _| panic!("inspect is not dispatched here: {}", req.command),
        )
    };
    let mut replies = inspect(linked.join("lib.rs"), 1).await;
    // The call leaves the registry once it was answered here or handed to its
    // own thread. Only the second is a read without a question.
    wait_for(|| !active_tool_call_is_registered(&f.active, route_key(41, 1), 1)).await;
    let answered = replies
        .try_recv()
        .map(|reply| String::from_utf8_lossy(&reply.body).into_owned());
    assert!(answered.is_err(), "{answered:?}");

    let asked = receive_tool_reply(inspect(f.dir.path().join("elsewhere.txt"), 2).await).await;
    assert_eq!(code(&asked), "access_pending", "{asked}");
    assert_eq!(cards(&f).len(), 1);
}

/// Searches find the files of an approved folder as they do in the project,
/// also those of a repository inside it, and nobody is asked.
#[tokio::test]
async fn searches_cover_an_approved_project_folder_without_a_card() {
    let _lock = CONSENT_TEST_LOCK.lock().await;
    let f = unstored_head();
    set_hold_budget_for_test(Some(Duration::from_millis(300)));
    set_outside(&f, OutsideProject::Ask);
    let root = f.worker.project_root.clone();
    let library = aft_base::policy_path::policy_path(f.dir.path()).join("library");
    std::fs::create_dir_all(library.join("nested/.git")).unwrap();
    for name in ["first.txt", "nested/second.txt"] {
        std::fs::write(library.join(name), "approved_folder_marker\n").unwrap();
    }
    let head = identity(&root, Some(stamp("head", "head", None)));
    f.ctx.set_canonical_cache_root(root.clone());
    let publish = |folders: &[&Path]| {
        let mut readers = aft_engine::context::external_checkouts::ProjectFolderReaders::default();
        for folder in folders {
            let identity = aft_base::dir_identity::dir_identity(folder).unwrap();
            readers.record_approved(&root, &head.session, folder, identity);
        }
        f.ctx.app().publish_project_folder_readers(readers);
    };
    publish(&[&library]);
    let calls = [
        (
            "grep",
            json!({"pattern":"approved_folder_marker","path":library}),
            scope_dispatch as DispatchFn,
        ),
        (
            "glob",
            json!({"pattern":"**/*.txt","path":library}),
            scope_dispatch,
        ),
        (
            "search",
            json!({"pattern":"approved_folder_marker","path":library}),
            aft_search_dispatch,
        ),
    ];
    for (index, (tool, arguments, dispatch)) in calls.iter().enumerate() {
        let reply = f
            .checkout_tool(&head, tool, arguments.clone(), 1 + index as u64, *dispatch)
            .await;
        assert_ne!(reply["isError"], true, "{tool}: {reply}");
        for name in ["first.txt", "second.txt"] {
            assert!(text(&reply).contains(name), "{tool} misses {name}: {reply}");
        }
    }
    assert!(f.fake.calls("consent.request").is_empty());
    publish(&[]);
    let (tool, arguments, dispatch) = &calls[0];
    let reply = f
        .checkout_tool(&head, tool, arguments.clone(), 9, *dispatch)
        .await;
    assert_eq!(code(&reply), "access_pending", "{reply}");
}
