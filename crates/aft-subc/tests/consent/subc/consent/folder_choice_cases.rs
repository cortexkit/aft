use super::*;
use std::borrow::Cow;

/// Decode the optional members before the older request decoder runs. Compare
/// them on repeat filings as Approvals does; the same key isn't a new card.
pub(super) fn check_request<'a>(
    state: &mut FakeState,
    request: &'a Value,
) -> Result<Cow<'a, Value>, ConsentError> {
    let invalid = |field| fake_refusal("invalid_params", field);
    let Some(scopes) = request.get("scopes") else {
        if request.get("suggested_is").is_some() {
            return Err(invalid("suggested_is"));
        }
        if state.folder_choice
            && request["call_key"]
                .as_str()
                .is_some_and(|key| state.folder_requests.contains_key(key))
        {
            return Err(invalid("scopes differ from the first filing"));
        }
        return Ok(Cow::Borrowed(request));
    };
    if !state.folder_choice
        || request["kind"] != "tool_permission"
        || !matches!(request["operation"].as_str(), Some("read" | "write"))
        || request.get("head_policy").is_some()
        || !scopes.as_array().is_some_and(|scopes| {
            (2..=8).contains(&scopes.len()) && scopes.contains(&request["pattern"])
        })
    {
        return Err(invalid("scopes"));
    }
    if !matches!(request["suggested_is"].as_str(), Some("folder" | "project")) {
        return Err(invalid("suggested_is"));
    }
    let mut inner: Option<&Path> = None;
    for scope in scopes.as_array().unwrap() {
        let directory = scope
            .as_str()
            .and_then(|scope| scope.strip_suffix(if cfg!(windows) { r"\**" } else { "/**" }))
            .filter(|path| approvals_accepts_path(path))
            .ok_or_else(|| invalid("scopes"))?;
        let directory = Path::new(directory);
        if inner.is_some_and(|inner| inner == directory || !inner.starts_with(directory)) {
            return Err(invalid("scopes are not strictly nested"));
        }
        inner = Some(directory);
    }
    let key = request["call_key"]
        .as_str()
        .ok_or_else(|| invalid("call_key"))?;
    match state.folder_requests.get(key) {
        Some(previous) if previous != request => return Err(invalid("filing differs")),
        Some(_) => {}
        None => {
            state
                .folder_requests
                .insert(key.to_owned(), request.clone());
        }
    }
    let mut base = request.clone();
    let object = base.as_object_mut().unwrap();
    object.remove("scopes");
    object.remove("suggested_is");
    Ok(Cow::Owned(base))
}

fn head_with_choice(enabled: bool) -> Fixture {
    let fake = FakeCingulate::up();
    fake.state.lock().unwrap().folder_choice = enabled;
    let mut f = fixture(fake);
    // Only a Fonso's own questions list folders.
    let mut stamp = stamp("head", "head", None);
    stamp.attributes.agent_id = Some("agent-choice".into());
    f.head = identity(&f.head_root, Some(stamp));
    access_grants::register(&f.head, &f.ctx).unwrap();
    f
}

fn fixture_with_choice(enabled: bool) -> (Fixture, PathBuf, PathBuf, PathBuf) {
    let f = head_with_choice(enabled);
    let outer = aft_base::policy_path::policy_path(&f.dir.path().join("outer"));
    let repo = outer.join("repo");
    let parent = repo.join("src");
    std::fs::create_dir_all(&parent).unwrap();
    std::fs::create_dir(repo.join(".git")).unwrap();
    (f, parent, repo, outer)
}

fn file(folder: &Path, name: &str) -> PathBuf {
    let path = folder.join(name);
    std::fs::write(&path, name).unwrap();
    path
}

fn answer(f: &Fixture, request: &Value, granted_pattern: Option<String>) {
    let mut response = json!({"state":"settled", "outcome":"allow_scope", "answered_by":"user"});
    if let Some(selected) = granted_pattern {
        response["granted_pattern"] = json!(selected);
    }
    f.fake
        .answer(request["call_key"].as_str().unwrap(), response);
}

fn head_asks(f: &Fixture) -> Vec<asks::AskRecord> {
    asks::for_scope(
        &f.ctx.db().unwrap().lock().unwrap(),
        &access_grants::scope_key(&f.head),
    )
    .unwrap()
}

fn head_grants(f: &Fixture) -> Vec<AccessGrant> {
    aft_engine::db::access_grants::list(
        &f.ctx.db().unwrap().lock().unwrap(),
        &access_grants::scope_key(&f.head),
    )
    .unwrap()
}

async fn park(f: &Fixture, path: &Path, corr: u64) -> Value {
    set_hold_budget_for_test(Some(Duration::from_millis(300)));
    let reply = f.read(&f.head, path, corr).await;
    assert_eq!(code(&reply), "access_pending", "{reply}");
    f.fake.calls("consent.request").last().unwrap().clone()
}

/// Older AFTs match the stored pattern against the file and its ancestors.
fn legacy_scope(record: &asks::AskRecord) -> Option<PathBuf> {
    let grant = record.pending.as_ref()?.file()?;
    let pattern = record.request.as_ref()?["pattern"].as_str()?;
    if grant.path.to_str()? == pattern {
        return Some(grant.path.clone());
    }
    grant.path.parent()?.ancestors().find_map(|ancestor| {
        ancestor.parent()?;
        (folder_pattern(ancestor) == pattern).then(|| ancestor.to_path_buf())
    })
}

#[tokio::test]
async fn folder_choice_saves_the_narrower_suggested_or_wider_folder() {
    let _lock = CONSENT_TEST_LOCK.lock().await;
    for index in 0..3 {
        let (f, parent, repo, outer) = fixture_with_choice(true);
        let selected = [&parent, &repo, &outer][index];
        let first = file(&parent, "first.txt");
        let inside = file(selected, "inside.txt");
        let outside = file(selected.parent().unwrap(), "outside.txt");
        let request = park(&f, &first, 801).await;
        assert_eq!(request["pattern"], folder_pattern(&repo));
        assert_eq!(request["suggested_is"], "project");
        assert_eq!(
            request["scopes"].as_array().unwrap()[..3],
            [
                folder_pattern(&parent),
                folder_pattern(&repo),
                folder_pattern(&outer)
            ]
            .map(|name| json!(name))
        );

        let row = head_asks(&f).pop().unwrap();
        assert_eq!(legacy_scope(&row).as_ref(), Some(&parent));
        assert!(
            parent.starts_with(selected),
            "old AFT may only save inside the chosen folder"
        );
        let (prepared, _) = open_prepared(row).unwrap();
        assert_eq!(advertised_scope(&prepared).unwrap().path, repo);

        answer(&f, &request, Some(folder_pattern(selected)));
        let allowed = f.settled_read(&f.head, &first, 802).await;
        assert!(text(&allowed).contains("first.txt"), "{allowed}");
        let shown = aft_base::windows_path::consent_path_text(selected).unwrap();
        assert!(
            text(&allowed).contains(&format!("Saved folder permission for {}.", json!(shown))),
            "{allowed}"
        );
        assert_eq!(
            head_grants(&f),
            [AccessGrant {
                path: selected.clone(),
                kind: GrantKind::Subtree,
                operation: AccessOperation::Read,
            }]
        );
        {
            let db = f.ctx.db().unwrap();
            let rows =
                aft_subc::testing::permissions::list(&db.lock().unwrap(), None, &[]).unwrap();
            let rows = rows["grants"].as_array().unwrap();
            assert_eq!(rows.len(), 1);
            let page_path = if cfg!(windows) {
                path_for_page(selected)
            } else {
                selected.display().to_string()
            };
            assert_eq!(rows[0]["subject_label"], page_path);
        }

        let count = f.fake.calls("consent.request").len();
        let allowed = f.read(&f.head, &inside, 803).await;
        assert!(text(&allowed).contains("inside.txt"), "{allowed}");
        assert_eq!(f.fake.calls("consent.request").len(), count);
        assert_eq!(park(&f, &outside, 804).await["paths"], json!([outside]));
    }
}

fn path_for_page(path: &Path) -> String {
    aft_base::windows_path::consent_path_text(path)
        .unwrap()
        .into_owned()
}

#[tokio::test]
async fn folder_choice_missing_granted_pattern_runs_once_but_unoffered_is_refused() {
    let _lock = CONSENT_TEST_LOCK.lock().await;
    for unexpected in [false, true] {
        let (f, parent, _, _) = fixture_with_choice(true);
        let first = file(&parent, "first.txt");
        let request = park(&f, &first, 811).await;
        assert!(request["scopes"].is_array());
        if !unexpected {
            f.fake.state.lock().unwrap().folder_choice = false;
        }
        answer(
            &f,
            &request,
            unexpected.then(|| folder_pattern(&parent.join("unoffered"))),
        );
        let reply = f.settled_read(&f.head, &first, 812).await;
        if unexpected {
            assert_eq!(code(&reply), "access_declined", "{reply}");
        } else {
            assert!(text(&reply).contains("first.txt"), "{reply}");
            assert!(f.fake.calls("consent.request")[1].get("scopes").is_none());
        }
        assert!(!text(&reply).contains("Saved folder permission"));
        assert!(head_grants(&f).is_empty());
        let new = park(&f, &first, 813).await;
        assert_ne!(new["call_key"], request["call_key"]);
    }
}

#[tokio::test]
async fn folder_choice_survives_reopening_aft_db_before_the_answer() {
    let _lock = CONSENT_TEST_LOCK.lock().await;
    let (f, parent, _, outer) = fixture_with_choice(true);
    let first = file(&parent, "first.txt");
    let inside_wider_only = file(&outer, "wider.txt");
    let request = park(&f, &first, 821).await;
    install_test_transport(None);
    reopen_consent_database(&f);
    answer(&f, &request, Some(folder_pattern(&outer)));
    install_test_transport(Some(Arc::new(SharedFake(Arc::clone(&f.fake)))));
    let reply = f.settled_read(&f.head, &first, 822).await;
    assert!(text(&reply).contains("first.txt"), "{reply}");
    let asked = [request.clone(), request];
    assert_eq!(f.fake.calls("consent.request"), asked);
    let second = f.read(&f.head, &inside_wider_only, 823).await;
    assert_ne!(second["isError"], true, "{second}");
    assert!(text(&second).contains("wider.txt"), "{second}");
    assert_eq!(f.fake.calls("consent.request"), asked, "{second}");
}

#[tokio::test]
async fn folder_choice_parked_wider_answer_covers_a_new_call_outside_the_suggestion() {
    let _lock = CONSENT_TEST_LOCK.lock().await;
    let (f, parent, _, outer) = fixture_with_choice(true);
    let first = file(&parent, "first.txt");
    let inside_wider_only = file(&outer, "wider.txt");
    let request = park(&f, &first, 825).await;
    answer(&f, &request, Some(folder_pattern(&outer)));
    let reply = f.read(&f.head, &inside_wider_only, 826).await;
    assert!(text(&reply).contains("wider.txt"), "{reply}");
    assert!(text(&reply).contains("Saved folder permission"), "{reply}");
    assert_eq!(f.fake.calls("consent.request"), [request]);
    assert_eq!(head_grants(&f)[0].path, outer);
}

#[tokio::test]
async fn folder_choice_write_saves_only_write_and_the_chosen_folder() {
    let _lock = CONSENT_TEST_LOCK.lock().await;
    let (f, parent, repo, _) = fixture_with_choice(true);
    let first = file(&parent, "first.txt");
    let send = |corr| {
        f.send_tool(
            &f.head,
            "write",
            json!({"path":first, "content":"updated"}),
            corr,
            scope_dispatch,
        )
    };
    set_hold_budget_for_test(Some(Duration::from_millis(300)));
    let pending = receive_tool_reply(send(827).await).await;
    assert_eq!(code(&pending), "access_pending", "{pending}");
    let request = &f.fake.calls("consent.request")[0];
    assert_eq!(request["pattern"], folder_pattern(&repo));
    assert_eq!(request["operation"], "write");
    answer(&f, request, Some(folder_pattern(&parent)));
    let reply = f.settled_reply(send(828)).await;
    assert_eq!(
        std::fs::read_to_string(&first).unwrap(),
        "updated",
        "{reply}"
    );
    assert_eq!(
        head_grants(&f),
        [AccessGrant {
            path: parent,
            kind: GrantKind::Subtree,
            operation: AccessOperation::Write,
        }]
    );
}

#[tokio::test]
async fn folder_choice_missing_tree_saves_a_level_and_matches_resolved_writes() {
    let _lock = CONSENT_TEST_LOCK.lock().await;
    let f = head_with_choice(true);
    let base = aft_base::policy_path::policy_path(f.dir.path());
    let selected = base.join("papers");
    let parent = selected.join("june").join("letters");
    let first = parent.join("first.txt");
    let send = |path: &Path, corr| {
        f.send_tool(
            &f.head,
            "write",
            json!({"path":path, "content":"new contents"}),
            corr,
            scope_dispatch,
        )
    };
    set_hold_budget_for_test(Some(Duration::from_millis(300)));
    let pending = receive_tool_reply(send(&first, 881).await).await;
    assert_eq!(code(&pending), "access_pending", "{pending}");
    let request = &f.fake.calls("consent.request")[0];
    assert_eq!(request["pattern"], folder_pattern(&parent));
    assert_eq!(request["suggested_is"], "folder");
    assert_eq!(
        request["scopes"].as_array().unwrap()[..3],
        [
            folder_pattern(&parent),
            folder_pattern(&selected.join("june")),
            folder_pattern(&selected)
        ]
        .map(|name| json!(name))
    );
    assert!(!selected.exists());

    answer(&f, request, Some(folder_pattern(&selected)));
    let reply = f.settled_reply(send(&first, 882)).await;
    assert_eq!(
        std::fs::read_to_string(&first).unwrap(),
        "new contents",
        "{reply}"
    );
    assert_eq!(
        head_grants(&f),
        [AccessGrant {
            path: selected.clone(),
            kind: GrantKind::Subtree,
            operation: AccessOperation::Write,
        }]
    );
    let count = f.fake.calls("consent.request").len();
    let second = selected.join("second.txt");
    let reply = receive_tool_reply(send(&second, 883).await).await;
    assert_eq!(
        std::fs::read_to_string(&second).unwrap(),
        "new contents",
        "{reply}"
    );
    assert_eq!(f.fake.calls("consent.request").len(), count);

    let adjacent = base.join("adjacent.txt");
    let pending = receive_tool_reply(send(&adjacent, 884).await).await;
    assert_eq!(code(&pending), "access_pending", "{pending}");
    assert!(!adjacent.exists());

    let target = base.join("elsewhere");
    std::fs::rename(&selected, &target).unwrap();
    link_folder(&target, &selected);
    let redirected = selected.join("redirected.txt");
    let pending = receive_tool_reply(send(&redirected, 885).await).await;
    assert_eq!(code(&pending), "access_pending", "{pending}");
    assert!(!target.join("redirected.txt").exists());
    let requests = f.fake.calls("consent.request");
    assert_eq!(
        requests.last().unwrap()["paths"],
        json!([target.join("redirected.txt")])
    );
    assert_eq!(head_grants(&f)[0].path, selected);
}

#[tokio::test]
async fn folder_choice_worker_missing_tree_keeps_the_file_only() {
    let _lock = CONSENT_TEST_LOCK.lock().await;
    let f = head_with_choice(true);
    let path = f
        .head_root
        .join("missing")
        .join("letters")
        .join("first.txt");
    set_hold_budget_for_test(Some(Duration::from_millis(300)));
    let pending = f
        .tool("write", json!({"path":path, "content":"new"}), 886)
        .await;
    assert_eq!(code(&pending), "access_pending", "{pending}");
    let requests = f.fake.calls("consent.request");
    assert_eq!(requests[0]["pattern"], json!(path));
    assert!(requests[0].get("scopes").is_none());
}

async fn request_at(f: &Fixture, index: usize) -> Value {
    tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            if let Some(request) = f.fake.calls("consent.request").get(index) {
                break request.clone();
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the requested permission was filed")
}

#[tokio::test]
async fn folder_choice_head_single_missing_folder_never_saves_a_new_link_target() {
    let _lock = CONSENT_TEST_LOCK.lock().await;
    let f = head_with_choice(false);
    let base = aft_base::policy_path::policy_path(f.dir.path());
    let folder = base.join("missing");
    let path = folder.join("first.txt");
    let target = base.join("target");
    std::fs::create_dir(&target).unwrap();
    let send = |corr| {
        f.send_tool(
            &f.head,
            "write",
            json!({"path":path,"content":"new"}),
            corr,
            scope_dispatch,
        )
    };
    set_hold_budget_for_test(None);
    let replies = send(887).await;
    let original = request_at(&f, 0).await;
    assert_eq!(original["pattern"], folder_pattern(&folder));
    assert!(original.get("scopes").is_none());
    assert!(!folder.exists());
    link_folder(&target, &folder);
    answer(&f, &original, None);

    let next = request_at(&f, 1).await;
    assert_eq!(next["paths"], json!([target.join("first.txt")]));
    assert!(head_grants(&f).is_empty());
    assert!(!target.join("first.txt").exists());
    f.fake.answer(
        next["call_key"].as_str().unwrap(),
        json!({"state":"settled", "outcome":"deny"}),
    );
    assert_eq!(code(&receive_tool_reply(replies).await), "access_declined");
    #[cfg(unix)]
    std::fs::remove_file(&folder).unwrap();
    #[cfg(windows)]
    std::fs::remove_dir(&folder).unwrap();
    set_hold_budget_for_test(Some(Duration::from_millis(300)));
    assert_eq!(
        code(&receive_tool_reply(send(888).await).await),
        "access_pending"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn folder_choice_legacy_worker_folder_and_head_file_do_not_follow_new_links() {
    let _lock = CONSENT_TEST_LOCK.lock().await;
    for worker in [true, false] {
        let f = head_with_choice(false);
        let base = aft_base::policy_path::policy_path(&f.head_root);
        // A file directly under home cannot offer its containing folder.
        let home_file = (!worker).then(|| tempfile::NamedTempFile::new_in(test_home()).unwrap());
        let (shown, target, tool_path, target_path) = if worker {
            let shown = base.join("folder");
            std::fs::create_dir(&shown).unwrap();
            let child = file(&shown, "first.txt");
            let target = base.join("target");
            (shown, target.clone(), child, target.join("first.txt"))
        } else {
            let shown = aft_base::policy_path::policy_path(home_file.as_ref().unwrap().path());
            let target = file(base.parent().unwrap(), "target.txt");
            (shown.clone(), target.clone(), shown, target)
        };
        let identity = if worker { &f.worker } else { &f.head };
        set_hold_budget_for_test(None);
        let replies = f.send_read(identity, &tool_path, 889).await;
        let original = request_at(&f, 0).await;
        let pattern = if worker {
            folder_pattern(&shown)
        } else {
            shown.display().to_string()
        };
        assert_eq!(original["pattern"], pattern);
        assert!(original.get("scopes").is_none());
        let parked = base.join("parked");
        std::fs::rename(&shown, &parked).unwrap();
        std::os::unix::fs::symlink(&target, &shown).unwrap();
        if worker {
            std::fs::rename(&parked, &target).unwrap();
        }
        answer(&f, &original, None);

        let next = request_at(&f, 1).await;
        assert_eq!(next["paths"], json!([target_path]));
        assert!(f.worker_grants().is_empty());
        assert!(head_grants(&f).is_empty());
        f.fake.answer(
            next["call_key"].as_str().unwrap(),
            json!({"state":"settled", "outcome":"deny"}),
        );
        assert_eq!(code(&receive_tool_reply(replies).await), "access_declined");
        std::fs::remove_file(&shown).unwrap();
        let restore = if worker { &target } else { &parked };
        std::fs::rename(restore, &shown).unwrap();
        set_hold_budget_for_test(Some(Duration::from_millis(300)));
        let pending = f.read(identity, &tool_path, 890).await;
        assert_eq!(code(&pending), "access_pending", "{pending}");
    }
}

#[cfg(target_os = "macos")]
#[tokio::test]
async fn folder_choice_legacy_file_saves_through_macos_var_alias() {
    let _lock = CONSENT_TEST_LOCK.lock().await;
    let f = fixture(FakeCingulate::up());
    let temp = tempfile::tempdir_in("/var/tmp").unwrap();
    let original = file(temp.path(), "through-var.txt");
    let shown = aft_base::policy_path::policy_path(&original);
    assert!(shown.starts_with("/private/var/tmp"));
    set_hold_budget_for_test(Some(Duration::from_millis(300)));
    let pending = f.read(&f.worker, &original, 891).await;
    assert_eq!(code(&pending), "access_pending", "{pending}");
    let request = &f.fake.calls("consent.request")[0];
    assert_eq!(request["pattern"], json!(shown));
    answer(&f, request, None);
    let reply = f.settled_read(&f.worker, &original, 892).await;
    assert!(text(&reply).contains("through-var.txt"), "{reply}");
    assert_eq!(
        f.worker_grants(),
        [AccessGrant {
            path: shown,
            kind: GrantKind::File,
            operation: AccessOperation::Read,
        }]
    );
}

#[tokio::test]
async fn folder_choice_without_the_capability_files_the_legacy_request_bytes() {
    let _lock = CONSENT_TEST_LOCK.lock().await;
    let (f, parent, repo, _) = fixture_with_choice(false);
    let first = file(&parent, "first.txt");
    let request = park(&f, &first, 831).await;
    let old_params = json!({
        "args_hash": request["args_hash"],
        "call_key": request["call_key"],
        "kind": "tool_permission",
        "operation": "read",
        "paths": [aft_base::windows_path::consent_path_text(&first).unwrap()],
        "pattern": folder_pattern(&repo),
        "reason": "Covers reading everything in this folder and the folders in it. Places that are always closed, such as saved logins, stay closed.",
        "tool": "read",
    });
    assert_eq!(
        encode("consent.request", &request).unwrap(),
        encode("consent.request", &old_params).unwrap()
    );
    assert_eq!(head_asks(&f)[0].request.as_ref(), Some(&old_params));
    answer(&f, &request, Some(folder_pattern(&parent)));
    let reply = f.settled_read(&f.head, &first, 832).await;
    assert!(text(&reply).contains("first.txt"), "{reply}");
    assert_eq!(
        head_grants(&f)[0].path,
        repo,
        "ignore the field on a legacy request"
    );
}

#[tokio::test]
async fn folder_choice_leaves_a_sibling_outside_the_narrower_folder_open() {
    let _lock = CONSENT_TEST_LOCK.lock().await;
    let (f, parent, repo, _) = fixture_with_choice(true);
    let first = file(&parent, "first.txt");
    let inside = file(&parent, "inside.txt");
    let outside = file(&repo, "outside.txt");
    set_hold_budget_for_test(None);
    let (first_rx, inside_rx, outside_rx) = (
        f.send_read(&f.head, &first, 841).await,
        f.send_read(&f.head, &inside, 842).await,
        f.send_read(&f.head, &outside, 843).await,
    );
    let filed = || {
        let rows = head_asks(&f);
        (
            f.fake.calls("consent.request").len(),
            rows.len(),
            rows.iter()
                .filter(|row| row.elicitation_id.is_some())
                .count(),
        )
    };
    let deadline = Instant::now() + Duration::from_secs(30);
    while filed() != (3, 3, 3) {
        assert!(
            Instant::now() < deadline,
            "requests, saved questions and filed cards: {:?}",
            filed()
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let requests = f.fake.calls("consent.request");
    let request_for = |path: &Path| {
        requests
            .iter()
            .find(|request| {
                request["paths"][0]
                    == json!(aft_base::windows_path::consent_path_text(path).unwrap())
            })
            .unwrap()
    };
    answer(&f, request_for(&first), Some(folder_pattern(&parent)));
    let first = receive_tool_reply(first_rx).await;
    let inside = receive_tool_reply(inside_rx).await;
    assert!(text(&first).contains("first.txt"), "{first}");
    assert!(text(&inside).contains("inside.txt"), "{inside}");
    let withdrawals = f.fake.calls("consent.withdraw");
    assert_eq!(withdrawals.len(), 1);
    let open = head_asks(&f);
    assert_eq!(open.len(), 1);
    assert_eq!(
        open[0].call_key.as_deref(),
        request_for(&outside)["call_key"].as_str()
    );
    f.fake.answer(
        request_for(&outside)["call_key"].as_str().unwrap(),
        json!({"state":"settled", "outcome":"deny"}),
    );
    let outside = receive_tool_reply(outside_rx).await;
    assert_eq!(code(&outside), "access_declined", "{outside}");
}

#[tokio::test]
async fn folder_choice_does_not_save_a_folder_replaced_with_a_link() {
    let _lock = CONSENT_TEST_LOCK.lock().await;
    let (f, parent, repo, outer) = fixture_with_choice(true);
    let first = file(&parent, "first.txt");
    let target = outer.join("different-folder");
    let request = park(&f, &first, 851).await;
    assert_eq!(request["pattern"], folder_pattern(&repo));
    std::fs::rename(&parent, &target).unwrap();
    link_folder(&target, &parent);
    // Resend the original call and retain its original ask while it settles.
    // A one-call approval still cannot authorize a different resolved file.
    answer(&f, &request, Some(folder_pattern(&parent)));
    let reply = f.read(&f.head, &first, 852).await;
    assert_eq!(code(&reply), "access_pending", "{reply}");
    assert!(head_grants(&f).is_empty());
    let requests = f.fake.calls("consent.request");
    assert!(requests
        .iter()
        .any(|request| request["paths"][0] == json!(target.join("first.txt"))));
}

const RECORDED_ANSWERS: &str = include_str!("../../fixtures/folder-choice-v1/answers.json");
const RECORDED_REFUSALS: &str = include_str!("../../fixtures/folder-choice-v1/refusals.json");

#[test]
fn folder_choice_recordings_are_the_published_ones() {
    use sha2::{Digest, Sha256};
    let published = include_str!("../../fixtures/folder-choice-v1/SHA256SUMS");
    for (name, text) in [
        ("answers.json", RECORDED_ANSWERS),
        ("refusals.json", RECORDED_REFUSALS),
    ] {
        let sum = format!("{:x}", Sha256::digest(text.as_bytes()));
        assert!(
            published
                .lines()
                .any(|line| line.starts_with(&sum) && line.ends_with(name)),
            "{name}: {sum}"
        );
    }
}

/// What Approvals really sends after each choice, in every place where AFT
/// reads the outcome.
#[test]
fn folder_choice_recorded_answers_name_a_folder_of_the_question() {
    let recorded: Value = serde_json::from_str(RECORDED_ANSWERS).unwrap();
    for (choice, place) in [("narrower", 0), ("suggested", 4), ("wider", 5)] {
        let case = &recorded[choice];
        let filed = &case["file"]["request"]["params"];
        for method in ["await", "get", "withdraw"] {
            let record = &case[method]["reply"]["result"];
            assert!(
                matches!(
                    decode_record(record).unwrap(),
                    Settlement::Allow {
                        scope: true,
                        by_user: true
                    }
                ),
                "{choice} {method}: {record}"
            );
            assert_eq!(
                record["granted_pattern"], filed["scopes"][place],
                "{choice} {method}"
            );
        }
    }
}

/// The stand-in takes and refuses the same questions as Approvals.
#[cfg(unix)]
#[test]
fn folder_choice_stand_in_follows_the_recorded_refusals() {
    let answers: Value = serde_json::from_str(RECORDED_ANSWERS).unwrap();
    let refusals: Value = serde_json::from_str(RECORDED_REFUSALS).unwrap();
    let fake = FakeCingulate::up();
    let mut state = fake.state.lock().unwrap();
    state.folder_choice = true;
    for choice in ["narrower", "suggested", "wider"] {
        let filed = &answers[choice]["file"]["request"]["params"];
        assert!(check_request(&mut state, filed).is_ok(), "{choice}");
    }
    for case in [
        "duplicate",
        "empty-scopes",
        "kind-of-suggestion",
        "not-a-tree",
        "not-list",
        "not-string",
        "one-scope",
        "pattern-mismatch",
        "relative-folder",
        "suggestion-without-scopes",
        "too-many",
        "wrong-order",
    ] {
        let filed = &refusals[case]["request"]["params"];
        assert!(!filed.is_null(), "{case}");
        assert!(check_request(&mut state, filed).is_err(), "{case}");
    }
}
