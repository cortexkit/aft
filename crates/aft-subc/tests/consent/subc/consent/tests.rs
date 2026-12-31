use crate::prelude::*;
use aft_engine::access_policy::directory_scope::*;
use aft_engine::test_bridge::search_misc::{CountsTestExt as _, DaemonTestExt as _};
use aft_subc::testing::consent::*;
use std::collections::VecDeque;
#[cfg(unix)]
#[path = "card_check_tests.rs"]
mod card_check_tests;
#[cfg(unix)]
use card_check_tests::demand_check;
#[path = "consent_expiry_tests.rs"]
mod expiry_tests;
#[path = "folder_choice_cases.rs"]
mod folder_choice;
#[path = "consent_label_tests.rs"]
mod labels;
#[path = "consent_outside_setting_tests.rs"]
mod outside_setting;
#[cfg(unix)]
#[path = "consent_process_folder_tests.rs"]
mod process_folders;
#[cfg(unix)]
#[path = "consent_scope_sweep_tests.rs"]
mod scope_sweep;
use labels::assert_read_tree_scope_label;
#[cfg(unix)]
mod program_approvals {
    use super::*;
    use aft_engine::db::call_ledger as ledger;
    use aft_subc::testing::codemode::{self, Admission};
    include!("consent_running_tests.rs");
    include!("consent_held_update_tests.rs");
    include!("consent_security_audit_tests.rs");
    include!("consent_speech_end_tests.rs");
    mod rich_ui_records {
        include!("rich_ui_records.rs");
    }
    #[cfg(test)]
    mod outside_project_bash {
        use super::*;
        use aft_base::config::OutsideProject;

        async fn receive(replies: &mut mpsc::Receiver<WriterFrame>) -> Value {
            let reply = tokio::time::timeout(Duration::from_secs(10), replies.recv())
                .await
                .unwrap()
                .unwrap();
            serde_json::from_slice(&reply.body).unwrap()
        }

        #[tokio::test]
        async fn outside_project_shell_exec_card_only_for_the_outside_ask() {
            let _lock = CONSENT_TEST_LOCK.lock().await;
            // Remote wire tests also install a process-wide consent transport.
            let _transport = TestTransportGuard::lock().await;
            let f = fixture(FakeCingulate::up());
            f.ctx.update_config(|config| {
                config.sandbox.profile.head = crate::config::SandboxMode::Off;
                config.bash_permissions = true;
            });
            let controlled = Controlled::install(f.fake.clone());
            let run = program(&f, false, "run:outside-bash");
            let outside = f.dir.path().join("output.txt");
            std::fs::write(&outside, "not yet written").unwrap();
            // An input redirect on a directory builtin asks only for the outside file.
            let command = format!("cd . < '{}'", outside.display());
            let arguments = json!({"command": command});
            let dispatch =
                |req: RawRequest, ctx: &AppContext| crate::commands::bash::handle(&req, ctx);

            let mut replies = f
                .send_tool(&run, "bash", arguments.clone(), 9050, dispatch)
                .await;
            held(&mut replies).await;
            let card = controlled.request(0).await;
            assert_eq!(card["operation"], "exec");
            assert_eq!(card["command"], command);
            assert_eq!(
                std::fs::read_to_string(&outside).unwrap(),
                "not yet written"
            );
            controlled.answer(&card, "deny");
            assert_eq!(late(&f, &run, 9050).await["isError"], true);

            f.ctx.update_config(|config| {
                config.file_access.outside_project = OutsideProject::Refuse
            });
            let mut replies = f
                .send_tool(&run, "bash", arguments.clone(), 9051, dispatch)
                .await;
            let refused = receive(&mut replies).await;
            assert!(
                refused.to_string().contains("path_outside_root"),
                "{refused}"
            );
            assert_eq!(f.fake.calls("consent.request").len(), 1);
            assert_eq!(
                std::fs::read_to_string(&outside).unwrap(),
                "not yet written"
            );

            use crate::access_policy::{AccessGrant, AccessOperation, GrantKind};
            let write_command = format!("cd . > '{}'", outside.display());
            for (operation, corr) in [
                (AccessOperation::Read, 9055),
                (AccessOperation::Write, 9056),
            ] {
                crate::db::access_grants::insert(
                    &f.ctx.db().unwrap().lock().unwrap(),
                    &access_grants::policy_scope_key(&run),
                    &AccessGrant {
                        path: aft_base::policy_path::policy_path(&outside),
                        kind: GrantKind::File,
                        operation,
                    },
                )
                .unwrap();
                let mut replies = f
                    .send_tool(
                        &run,
                        "bash",
                        json!({"command":write_command}),
                        corr,
                        dispatch,
                    )
                    .await;
                let command_card = if operation == AccessOperation::Read {
                    let result = receive(&mut replies).await;
                    assert!(result.to_string().contains("path_outside_root"), "{result}");
                    None
                } else {
                    // The write grant clears the outside-file check, not the
                    // Bash command ask that lets rules match output redirects.
                    held(&mut replies).await;
                    let card = controlled.request(1).await;
                    assert_eq!(card["operation"], "exec");
                    assert_eq!(card["command"], write_command);
                    Some(card)
                };
                assert_eq!(
                    std::fs::read_to_string(&outside).unwrap(),
                    "not yet written"
                );
                if let Some(card) = command_card {
                    controlled.answer(&card, "allow_once");
                    let result = late(&f, &run, corr).await;
                    assert_ne!(result["isError"], true, "{result}");
                    assert_eq!(std::fs::read_to_string(&outside).unwrap(), "");
                }
            }
            let fresh = f.dir.path().join("ungranted-input.txt");
            std::fs::write(&fresh, "input").unwrap();
            let arguments = json!({"command":format!("cd . < '{}'", fresh.display())});
            f.ctx
                .update_config(|config| config.file_access.outside_project = OutsideProject::Allow);
            let mut replies = f.send_tool(&run, "bash", arguments, 9052, dispatch).await;
            let allowed = receive(&mut replies).await;
            assert_ne!(allowed["isError"], true, "{allowed}");
            assert!(allowed.get("held").is_none(), "{allowed}");
            assert_eq!(f.fake.calls("consent.request").len(), 2);

            let other = "printf still-requires-exec-approval";
            let mut replies = f
                .send_tool(&run, "bash", json!({"command": other}), 9053, dispatch)
                .await;
            held(&mut replies).await;
            let card = controlled.request(2).await;
            assert_eq!(card["operation"], "exec");
            assert_eq!(card["command"], other);
            controlled.answer(&card, "deny");
            assert_eq!(late(&f, &run, 9053).await["isError"], true);

            let invalid =
                json!({"command":"printf should-not-run", "wait":true, "background":true});
            for (setting, corr) in [(OutsideProject::Allow, 9054), (OutsideProject::Ask, 9057)] {
                f.ctx
                    .update_config(|config| config.file_access.outside_project = setting);
                let mut replies = f
                    .send_tool(&run, "bash", invalid.clone(), corr, dispatch)
                    .await;
                let refused = receive(&mut replies).await;
                assert!(
                    refused
                        .to_string()
                        .contains("wait:true cannot be used with background:true"),
                    "{refused}"
                );
            }
            assert_eq!(f.fake.calls("consent.request").len(), 3);
        }
    }
    struct Controlled {
        fake: Arc<FakeCingulate>,
        filed: Notify,
        changed: Arc<Notify>,
        scopes: StdMutex<Vec<ScopeSelector>>,
    }

    impl Controlled {
        fn install(fake: Arc<FakeCingulate>) -> Arc<Self> {
            let control = Arc::new(Self {
                fake,
                filed: Notify::new(),
                changed: Arc::new(Notify::new()),
                scopes: StdMutex::new(Vec::new()),
            });
            install_test_transport(Some(control.clone()));
            control
        }

        async fn request(&self, index: usize) -> Value {
            tokio::time::timeout(Duration::from_secs(30), async {
                loop {
                    let ready = self.filed.notified();
                    if let Some(request) = self.fake.calls("consent.request").get(index) {
                        return request.clone();
                    }
                    ready.await;
                }
            })
            .await
            .expect("consent request is sent")
        }

        fn answer(&self, request: &Value, outcome: &str) {
            self.fake.answer(
                request["call_key"].as_str().unwrap(),
                json!({"state":"settled", "outcome":outcome, "answered_by":"user"}),
            );
            self.changed.notify_waiters();
        }
    }

    impl ConsentTransport for Controlled {
        fn call(&self, call: ConsentCall) -> ConsentFuture {
            let mut wake = Box::pin(self.changed.clone().notified_owned());
            wake.as_mut().enable();
            if call.method == "consent.request" {
                self.scopes.lock().unwrap().push(call.scope.clone());
            }
            let first = self.fake.reply(call.method, &call.params);
            if call.method == "consent.request" {
                self.filed.notify_one();
            }
            let fake = self.fake.clone();
            // Register before the answer can arrive, like a long-polling service.
            Box::pin(async move {
                let reply = match first? {
                    Some(reply) => reply,
                    None => {
                        wake.await;
                        fake.reply(call.method, &call.params)?
                            .unwrap_or_else(|| json!({"state":"pending:user"}))
                    }
                };
                decode_result(&serde_json::to_vec(&json!({"result":reply})).unwrap())
            })
        }
    }

    pub(super) fn program(f: &Fixture, worker: bool, name: &str) -> RouteIdentity {
        f.ctx.bash_background().set_db_pool(f.ctx.db().unwrap());
        let base = if worker { &f.worker } else { &f.head };
        let mut stamp = serde_json::to_value(base.scope.as_ref().unwrap()).unwrap();
        stamp["attributes"] = if worker {
            json!({})
        } else {
            json!({"agent_id":"agent"})
        };
        let owner = identity(
            &base.project_root,
            Some(serde_json::from_value(stamp).unwrap()),
        );
        let parent = owner.scope.as_ref().unwrap().scope_ref.clone();
        let mut stamp = serde_json::to_value(stamp_scope(name, &parent)).unwrap();
        stamp["attributes"] = if worker {
            json!({"on_behalf_of_agent":"agent", "run_id":name})
        } else {
            json!({"agent_id":"agent", "run_id":name})
        };
        let mut run = identity(
            &owner.project_root,
            Some(serde_json::from_value(stamp).unwrap()),
        );
        let data = Arc::get_mut(&mut run.0).unwrap();
        data.call_mode = subc_protocol::call_mode::CallMode::Codemode;
        data.held_reply = true;
        data.tool_result_body = true;
        if let AuthenticatedPrincipal::RouteBind { principal_id, .. } = &mut data.spawn_principal {
            *principal_id = Some("reserved:basal".into());
        }
        data.run_scope
            .set(run_scope::RunScope::for_test(None))
            .unwrap();
        access_grants::register(&run, &f.ctx).unwrap();
        let route = route_key(41, 1);
        let routes = HashMap::from([(route_key(40, 1), owner), (route, run)]);
        match codemode::admit(
            &routes,
            route,
            Some(
                &json!({"name":"read", "preset":if worker {"worker"} else {"head"}, "arguments":{"path":"x"}}),
            ),
            |_| Some(Ok(codemode::EffectiveSavedPolicy::default())),
        ) {
            Admission::Owner(identity) => identity,
            Admission::Refused(error) => panic!(
                "program admission failed: {} {:?}",
                error.code, error.detail
            ),
            _ => panic!("program must resolve its owner"),
        }
    }

    fn stamp_scope(name: &str, parent: &str) -> subc_protocol::scope::ScopeStamp {
        serde_json::from_value(json!({
            "owner":{"kind":"reserved","module_id":"prefrontal"},"ref":name,"scope_epoch":7,
            "kind":"ephemeral","owner_authorized":true,"parent_state":"linked",
            "parent":{"owner":{"kind":"reserved","module_id":"prefrontal"},"ref":parent,"scope_epoch":7}
        })).unwrap()
    }

    pub(super) async fn held(replies: &mut mpsc::Receiver<WriterFrame>) {
        let reply = tokio::time::timeout(Duration::from_secs(30), replies.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(reply.header.ty, FrameType::Response);
        let body: Value = serde_json::from_slice(&reply.body).unwrap();
        let typed: cortexkit_role_tool_provider::result::ToolResult =
            serde_json::from_value(body.clone()).unwrap();
        cortexkit_role_tool_provider::result::validate(&typed).unwrap();
        assert_eq!(
            body,
            json!({"content":[{"type":"text","text":""}],"held":{"reason":"consent"}})
        );
    }

    pub(super) async fn late(f: &Fixture, identity: &RouteIdentity, corr: u64) -> Value {
        let key = tool_provider::LedgerEdge::key(identity, &format!("program-{corr}"));
        let entry = tokio::time::timeout(Duration::from_secs(15), async {
            loop {
                let entry = {
                    let db = f.ctx.db().unwrap();
                    let conn = db.lock().unwrap();
                    ledger::get(&conn, &key)
                        .unwrap()
                        .and_then(|row| row.late_entry)
                };
                if let Some(entry) = entry {
                    break serde_json::from_str::<Value>(&entry).unwrap();
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap_or_else(|_| {
            let db = f.ctx.db().unwrap();
            let row = ledger::get(&db.lock().unwrap(), &key).unwrap();
            panic!(
                "one terminal late result is retained: row={:?}, tasks={:?}",
                row,
                f.ctx.bash_background().list(100)
            );
        });
        assert_eq!(entry["kind"], "result", "{entry}");
        assert_eq!(entry["call_key"], format!("program-{corr}"));
        assert!(entry["result"].get("held").is_none());
        entry["result"].clone()
    }

    #[tokio::test]
    async fn head_program_read_held_allow_once_and_deny_are_terminal_late_results() {
        let _lock = CONSENT_TEST_LOCK.lock().await;
        let f = fixture(FakeCingulate::up());
        let controlled = Controlled::install(f.fake.clone());
        let run = program(&f, false, "run:allow");
        let path = f.dir.path().join("elsewhere.txt");
        let mut replies = f.send_read(&run, &path, 9001).await;
        held(&mut replies).await;
        let request = controlled.request(0).await;
        assert!(request.get("head_policy").is_none());
        assert_eq!(controlled.scopes.lock().unwrap()[0].scope_ref, "run:allow");
        controlled.answer(&request, "allow_once");
        let result = late(&f, &run, 9001).await;
        assert!(
            result["content"][0]["text"]
                .as_str()
                .unwrap()
                .contains("unheld contents"),
            "{result}"
        );
        assert_ne!(result["isError"], true);
        let mut replies = f.send_read(&run, &path, 9002).await;
        held(&mut replies).await;
        let request = controlled.request(1).await;
        controlled.answer(&request, "deny");
        let result = late(&f, &run, 9002).await;
        assert_eq!(result["isError"], true);
        assert_eq!(result["errorCode"], "access_declined");
        let db = f.ctx.db().unwrap();
        let conn = db.lock().unwrap();
        assert!(
            aft_engine::db::access_grants::list(&conn, &access_grants::policy_scope_key(&run))
                .unwrap()
                .is_empty()
        );
    }

    #[tokio::test]
    async fn head_program_budget_is_shared_across_calls_but_not_runs() {
        let _lock = CONSENT_TEST_LOCK.lock().await;
        let f = fixture(FakeCingulate::up());
        let controlled = Controlled::install(f.fake.clone());
        let run = program(&f, false, "run:budget");
        // AFT names the resolved path in consent requests.
        let path = std::fs::canonicalize(f.dir.path())
            .unwrap()
            .join("elsewhere.txt");
        let mut replies = f.send_read(&run, &path, 9011).await;
        held(&mut replies).await;
        let request = controlled.request(0).await;
        run.run_scope
            .get()
            .unwrap()
            .permission_budget
            .advance(Duration::from_secs(400));
        controlled.answer(&request, "deny");
        assert_eq!(late(&f, &run, 9011).await["errorCode"], "access_declined");
        let mut replies = f.send_read(&run, &path, 9012).await;
        held(&mut replies).await;
        controlled.request(1).await;
        run.run_scope
            .get()
            .unwrap()
            .permission_budget
            .advance(Duration::from_secs(201));
        controlled.changed.notify_waiters();
        let timeout = late(&f, &run, 9012).await;
        assert_eq!(timeout["errorCode"], "access_timeout");
        assert!(timeout["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains(&format!(
                "Outside access denied (access_timeout) for read {}.",
                path.display()
            )));
        let mut replies = f.send_read(&run, &path, 9013).await;
        held(&mut replies).await;
        assert_eq!(late(&f, &run, 9013).await["errorCode"], "access_timeout");
        let other = program(&f, false, "run:independent");
        let mut replies = f.send_read(&other, &path, 9014).await;
        held(&mut replies).await;
        let request = controlled.request(3).await;
        assert!(
            other.run_scope.get().unwrap().permission_budget.remaining() > Duration::from_secs(599)
        );
        controlled.answer(&request, "allow_once");
        assert_ne!(late(&f, &other, 9014).await["isError"], true);
    }

    #[tokio::test]
    async fn worker_program_and_route_without_held_reply_stay_unavailable() {
        let _lock = CONSENT_TEST_LOCK.lock().await;
        let f = fixture(FakeCingulate::up());
        for (index, mut run) in [
            program(&f, true, "run:worker"),
            program(&f, false, "run:legacy"),
        ]
        .into_iter()
        .enumerate()
        {
            if index == 1 {
                Arc::get_mut(&mut run.0).unwrap().held_reply = false;
            }
            assert_eq!(access_grants::ask_route(&run), AskRoute::Unavailable);
            let result = f
                .read(
                    &run,
                    &f.dir.path().join("elsewhere.txt"),
                    9020 + index as u64,
                )
                .await;
            assert!(
                result.to_string().contains("permission_ask_unavailable"),
                "{result}"
            );
        }
        assert!(f.fake.calls("consent.request").is_empty());
    }

    #[tokio::test]
    async fn ended_program_resends_original_key_settles_answer_and_runs_nothing() {
        let _lock = CONSENT_TEST_LOCK.lock().await;
        let f = fixture(FakeCingulate::up());
        let controlled = Controlled::install(f.fake.clone());
        let run = program(&f, false, "run:ended");
        let mut replies = f
            .send_read(&run, &f.dir.path().join("elsewhere.txt"), 9030)
            .await;
        held(&mut replies).await;
        let request = controlled.request(0).await;
        run.run_scope.get().unwrap().end_for_test();
        controlled.answer(&request, "allow_scope");
        assert_eq!(late(&f, &run, 9030).await["errorCode"], "access_withdrawn");
        let replay = controlled.request(1).await;
        assert_eq!(replay["call_key"], request["call_key"]);
        assert_eq!(f.fake.calls("consent.withdraw").len(), 1);
        let db = f.ctx.db().unwrap();
        let conn = db.lock().unwrap();
        assert!(asks::for_scope(&conn, &access_grants::scope_key(&run))
            .unwrap()
            .is_empty());
        assert!(
            aft_engine::db::access_grants::list(&conn, &access_grants::policy_scope_key(&run))
                .unwrap()
                .is_empty()
        );
    }

    #[tokio::test]
    async fn program_consent_failures_are_held_then_refused_without_running() {
        let _lock = CONSENT_TEST_LOCK.lock().await;
        for case in ["unreachable", "malformed", "refused"] {
            let f = fixture(FakeCingulate::up());
            let controlled = Controlled::install(f.fake.clone());
            let run = program(&f, false, &format!("run:{case}"));
            if case == "unreachable" {
                f.fake.state.lock().unwrap().up = false;
            }
            let mut replies = f
                .send_read(&run, &f.dir.path().join("elsewhere.txt"), 9050)
                .await;
            held(&mut replies).await;
            if case != "unreachable" {
                let request = controlled.request(0).await;
                let answer = if case == "malformed" {
                    json!({"state":"settled", "outcome":"allow_once", "answered_by":false})
                } else {
                    json!({"state":"refused:access_not_placed", "outcome":"access_not_placed"})
                };
                f.fake.answer(request["call_key"].as_str().unwrap(), answer);
                controlled.changed.notify_waiters();
            }
            let result = late(&f, &run, 9050).await;
            assert_eq!(result["isError"], true, "{case}: {result}");
            assert!(
                matches!(
                    result["errorCode"].as_str(),
                    Some("access_unavailable" | "access_not_placed")
                ),
                "{case}: {result}"
            );
        }
    }

    /// A held call whose scope gets a higher epoch loses its way to its card.
    /// It still ends with one ordinary result, which the caller collects by
    /// its own identity on whatever route it has now.
    #[tokio::test]
    async fn a_held_call_whose_epoch_was_replaced_leaves_an_ordinary_late_result() {
        let _lock = CONSENT_TEST_LOCK.lock().await;
        let f = fixture(FakeCingulate::up());
        let controlled = Controlled::install(f.fake.clone());
        let run = program(&f, false, "run:replaced-epoch");
        let mut replies = f
            .send_read(&run, &f.dir.path().join("elsewhere.txt"), 9060)
            .await;
        held(&mut replies).await;
        controlled.request(0).await;
        f.fake.state.lock().unwrap().scope_gone = true;
        controlled.changed.notify_waiters();

        // `late` also checks that the entry's kind is "result".
        let result = late(&f, &run, 9060).await;
        assert_eq!(result["isError"], true, "{result}");
        assert_eq!(result["errorCode"], "access_unavailable", "{result}");
        assert!(!result.to_string().contains("unheld contents"), "{result}");
        assert!(f.fake.calls("consent.withdraw").is_empty());

        let mut newer = serde_json::to_value(run.scope.as_ref().unwrap()).unwrap();
        newer["scope_epoch"] = json!(8);
        let mut newer = identity(
            &run.project_root,
            Some(serde_json::from_value(newer).unwrap()),
        );
        if let AuthenticatedPrincipal::RouteBind { principal_id, .. } =
            &mut Arc::get_mut(&mut newer.0).unwrap().spawn_principal
        {
            *principal_id = Some("reserved:basal".into());
        }
        let custodian = tool_provider::LedgerEdge::key(&newer, "").carrier;
        let page: Value = serde_json::from_slice(
            &ledger::late_results(
                &f.ctx.db().unwrap().lock().unwrap(),
                &custodian,
                ledger::provider_incarnation(),
                None,
                None,
                ledger::now_ms(),
                1024 * 1024,
            )
            .unwrap()
            .unwrap(),
        )
        .unwrap();
        let entries = page["entries"].as_array().unwrap();
        assert_eq!(entries.len(), 1, "{page}");
        assert_eq!(entries[0]["call_key"], "program-9060");
        assert_eq!(entries[0]["scope_epoch"], 7);
        assert_eq!(entries[0]["result"], result);
    }

    #[tokio::test]
    async fn program_timeout_sentences_are_pinned_for_read_and_bash() {
        let _lock = CONSENT_TEST_LOCK.lock().await;
        let f = fixture(FakeCingulate::up());
        let call = scope_probe_call(&f, Path::new("/outside/file"));
        let file = Permission::File(AccessGrant {
            path: "/outside/file".into(),
            kind: GrantKind::File,
            operation: AccessOperation::Read,
        });
        let shell = Permission::Shell {
            command: "printf test".into(),
            cwd: "/project".into(),
            permissions: vec!["printf test".into()],
        };
        assert_eq!(
            refused_answer(&call, &file, ACCESS_TIMEOUT, None).data["message"],
            "Outside access denied (access_timeout) for read /outside/file."
        );
        assert_eq!(
            refused_answer(&call, &shell, ACCESS_TIMEOUT, None).data["message"],
            "Outside access denied (access_timeout) for exec /project."
        );
    }

    #[tokio::test]
    async fn program_folder_answer_persists_on_the_head_not_the_run() {
        let _lock = CONSENT_TEST_LOCK.lock().await;
        let f = fixture(FakeCingulate::up());
        let controlled = Controlled::install(f.fake.clone());
        let run = program(&f, false, "run:folder");
        // Grants are stored for the resolved path.
        let path = std::fs::canonicalize(f.dir.path())
            .unwrap()
            .join("elsewhere.txt");
        let mut replies = f.send_read(&run, &path, 9060).await;
        held(&mut replies).await;
        let request = controlled.request(0).await;
        controlled.answer(&request, "allow_scope");
        assert_ne!(late(&f, &run, 9060).await["isError"], true);
        let db = f.ctx.db().unwrap();
        let conn = db.lock().unwrap();
        assert!(
            aft_engine::db::access_grants::list(&conn, &access_grants::scope_key(&run))
                .unwrap()
                .is_empty()
        );
        let grants =
            aft_engine::db::access_grants::list(&conn, &access_grants::scope_key(&f.head)).unwrap();
        assert!(grants
            .iter()
            .any(|grant| grant.covers(AccessOperation::Read, &path)));
    }
}

#[path = "sandbox_escape_tests.rs"]
mod sandbox_escape_tests;
#[cfg(windows)]
#[path = "consent_windows_path_tests.rs"]
mod windows_paths;

/// Consent tests share a fake transport and time limits for approval answers and directory checks.
static CONSENT_TEST_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

struct DirectoryScopeProbeBudgetOverride(u64);

impl DirectoryScopeProbeBudgetOverride {
    fn generous() -> Self {
        Self(DIRECTORY_SCOPE_PROBE_OVERRIDE_MS.swap(10_000, Ordering::SeqCst))
    }
}

impl Drop for DirectoryScopeProbeBudgetOverride {
    fn drop(&mut self) {
        DIRECTORY_SCOPE_PROBE_OVERRIDE_MS.store(self.0, Ordering::SeqCst);
    }
}

#[derive(Default)]
struct FakeState {
    up: bool,
    /// The daemon refuses the asking scope's routes to Cingulate, as it does
    /// for an epoch that a newer one replaced.
    scope_gone: bool,
    calls: Vec<(String, Value)>,
    filing_scopes: Vec<ScopeSelector>,
    /// Elicitation id per consent call key: the same key returns the same ask.
    asks: HashMap<String, String>,
    /// Settled replies per elicitation id.
    answers: HashMap<String, Value>,
    await_errors: VecDeque<ConsentError>,
    /// Asks withdrawn through `consent.withdraw`: a later `consent.await`
    /// for the same id reports `access_withdrawn`, like Cingulate, so a
    /// sibling covered by a folder grant resumes without a second answer.
    withdrawn: std::collections::HashSet<String>,
    /// Pending sandbox approval requests, keyed by their elicitation ID.
    sandbox_requests: HashMap<String, Value>,
    #[cfg(unix)]
    sandbox_escape_always: bool,
    sandbox_escape_partly_read: bool,
    sandbox_escape_command_note: bool,
    folder_choice: bool,
    folder_requests: HashMap<String, Value>,
    report_refusal: Option<String>,
    /// An Approvals version that knows no Windows paths.
    unix_paths_only: bool,
    macos: bool,
    cards: HashMap<(String, String), String>,
    next_id: usize,
}

impl FakeState {
    fn new_id(&mut self) -> String {
        self.next_id += 1;
        format!("acc_{}", self.next_id)
    }
}

// Accept only declared fields, correct types, absolute paths, nonblank strings
// and applicable size/line limits, matching Cingulate's access request decoder.
// Malformed requests receive the same named refusal instead of a test-double success.
#[derive(serde::Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
enum FakeAccessRequest {
    SandboxEscape {
        sandbox_escape: sandbox_escape::CardFields,
    },
    ToolPermission {
        call_key: String,
        tool: String,
        operation: String,
        paths: Vec<String>,
        #[serde(default)]
        command: Option<String>,
        reason: String,
        args_hash: String,
        #[serde(default)]
        schema_pin: Option<String>,
        pattern: String,
        #[serde(default)]
        head_policy: Option<String>,
    },
    MacosPermission {
        folder: String,
        program: String,
        steps: String,
    },
}

/// The path spellings Approvals accepts, written out here on purpose: a check
/// that called AFT's own function would accept whatever AFT sends.
fn approvals_accepts_path(path: &str) -> bool {
    if path.contains('\0') {
        return false;
    }
    if path.starts_with('/') {
        return true;
    }
    let names = if let Some(share) = path.strip_prefix(r"\\") {
        if !share.contains('\\') {
            return false;
        }
        share
    } else {
        match path.as_bytes() {
            [b'A'..=b'Z', b':', b'\\'] => return true,
            [b'A'..=b'Z', b':', b'\\', ..] => &path[3..],
            _ => return false,
        }
    };
    names
        .split('\\')
        .all(|name| !matches!(name, "" | "." | ".." | "?") && !name.contains([':', '/']))
}

/// The display pattern of a card that offers a whole folder.
fn folder_pattern(folder: &Path) -> String {
    format!("{}{}**", folder.display(), std::path::MAIN_SEPARATOR)
}

/// A link to a folder. On Windows it is a junction, which needs no special
/// right to make.
fn link_folder(target: &Path, link: &Path) {
    #[cfg(unix)]
    std::os::unix::fs::symlink(target, link).unwrap();
    #[cfg(windows)]
    {
        let made = std::process::Command::new("cmd")
            .args(["/D", "/C", "mklink", "/J"])
            .args([link, target])
            .output()
            .unwrap();
        assert!(made.status.success(), "{made:?}");
    }
}

fn fake_refusal(code: &str, message: &str) -> ConsentError {
    ConsentError::Refused {
        code: code.into(),
        message: message.into(),
    }
}

impl FakeAccessRequest {
    fn decode(params: &Value) -> Result<Self, ConsentError> {
        let request: Self = serde_json::from_value(params.clone())
            .map_err(|error| fake_refusal("elicitation_invalid_request", &error.to_string()))?;
        let invalid = |message| fake_refusal("elicitation_invalid_request", message);
        match &request {
            Self::SandboxEscape { sandbox_escape } => {
                sandbox_escape
                    .validate()
                    .map_err(|message| invalid(message))?;
                for path in [&sandbox_escape.cwd, &sandbox_escape.shell] {
                    if !approvals_accepts_path(path) {
                        return Err(invalid("invalid sandbox_escape path"));
                    }
                }
            }
            Self::MacosPermission {
                folder,
                program,
                steps,
            } => {
                if !folder.starts_with('/')
                    || folder.contains('\0')
                    || program.trim().is_empty()
                    || steps.trim().is_empty()
                {
                    return Err(invalid(
                        "folder must be absolute; program and steps must be nonblank",
                    ));
                }
            }
            Self::ToolPermission {
                call_key,
                tool,
                operation,
                paths,
                command,
                reason,
                args_hash,
                schema_pin,
                pattern,
                head_policy,
            } => {
                if tool.chars().count() > 64
                    || [call_key, tool, args_hash, pattern]
                        .iter()
                        .any(|s| s.trim().is_empty())
                    || schema_pin.as_ref().is_some_and(|s| s.trim().is_empty())
                {
                    return Err(invalid(
                        "call_key, tool, args_hash, pattern and any schema_pin must be nonblank",
                    ));
                }
                if !matches!(operation.as_str(), "read" | "write" | "exec") {
                    return Err(invalid("operation must be read, write or exec"));
                }
                if paths.len() > 16 || paths.iter().any(|path| !approvals_accepts_path(path)) {
                    return Err(invalid("paths must contain at most 16 absolute paths"));
                }
                if (operation == "exec") != command.is_some()
                    || command
                        .as_ref()
                        .is_some_and(|c| c.trim().is_empty() || c.chars().count() > 600)
                {
                    return Err(invalid(
                        "command is required for exec only and limited to 600 characters",
                    ));
                }
                if reason.trim().is_empty()
                    || reason.chars().count() > 160
                    || reason.contains(['\r', '\n', '\0'])
                {
                    return Err(invalid(
                        "reason must be a nonblank single line of at most 160 characters",
                    ));
                }
                if head_policy
                    .as_ref()
                    .is_some_and(|p| !matches!(p.as_str(), "allow" | "not_held"))
                {
                    return Err(invalid("head_policy must be allow or not_held"));
                }
            }
        }
        Ok(request)
    }
}

/// A stand-in for Cingulate that keeps one ask per call key and long-polls.
#[derive(Default)]
struct FakeCingulate {
    state: StdMutex<FakeState>,
    execution_reported: tokio::sync::Notify,
    release_execution_report: StdMutex<Option<Arc<tokio::sync::Notify>>>,
}

impl FakeCingulate {
    fn up() -> Arc<Self> {
        let fake = Arc::new(Self::default());
        {
            let mut state = fake.state.lock().unwrap();
            state.up = true;
            // The fake service models a macOS Cingulate instance even when
            // the caller's permission probes are simulated on Linux.
            state.macos = true;
        }
        fake
    }

    fn calls(&self, method: &str) -> Vec<Value> {
        self.state
            .lock()
            .unwrap()
            .calls
            .iter()
            .filter(|(name, _)| name == method)
            .map(|(_, params)| params.clone())
            .collect()
    }

    fn answer(&self, call_key: &str, reply: Value) {
        let mut state = self.state.lock().unwrap();
        let id = state.asks[call_key].clone();
        state.answers.insert(id, reply);
    }

    fn reply(&self, method: &str, params: &Value) -> Result<Option<Value>, ConsentError> {
        let mut state = self.state.lock().unwrap();
        if !state.up {
            return Err(ConsentError::Unavailable("cingulate is not running".into()));
        }
        if state.scope_gone {
            return Err(ConsentError::ScopeGone(
                "route.open failed: scope_ended".into(),
            ));
        }
        state.calls.push((method.to_string(), params.clone()));
        match method {
            "consent.request" => {
                // Approvals only accepts `partly_read` while it declares the
                // capability, and never with `always_programs`.
                if params["kind"] == json!("sandbox_escape")
                    && params["sandbox_escape"].get("partly_read").is_some()
                    && !state.sandbox_escape_partly_read
                {
                    return Err(fake_refusal(
                        "elicitation_invalid_request",
                        "sandbox_escape has unknown member partly_read",
                    ));
                }
                if params["sandbox_escape"]["partly_read"] == json!(true)
                    && params["sandbox_escape"].get("always_programs").is_some()
                {
                    return Err(fake_refusal(
                        "elicitation_invalid_request",
                        "sandbox_escape always_programs cannot be combined with partly_read",
                    ));
                }
                let escape = &params["sandbox_escape"];
                if escape.get("command_note").is_some()
                    && (!state.sandbox_escape_command_note || escape["partly_read"] == json!(true))
                {
                    return Err(fake_refusal(
                        "elicitation_invalid_request",
                        "sandbox_escape does not accept a command_note here",
                    ));
                }
                let filed_path = params["paths"][0]
                    .as_str()
                    .or_else(|| params["sandbox_escape"]["cwd"].as_str());
                if state.unix_paths_only && filed_path.is_some_and(|path| !path.starts_with('/')) {
                    return Err(fake_refusal(
                        "elicitation_invalid_request",
                        "paths must contain at most 16 absolute paths",
                    ));
                }
                let base = folder_choice::check_request(&mut state, params)?;
                let key = match FakeAccessRequest::decode(base.as_ref())? {
                    FakeAccessRequest::SandboxEscape { sandbox_escape } => {
                        return Ok(Some(
                            state.file_sandbox_request(sandbox_escape.call_key, params),
                        ));
                    }
                    FakeAccessRequest::ToolPermission { call_key, .. } => call_key,
                    FakeAccessRequest::MacosPermission {
                        folder, program, ..
                    } => {
                        if !state.macos {
                            return Err(fake_refusal(
                                "access_macos_only",
                                "macOS permission cards require macOS",
                            ));
                        }
                        let key = (folder, program);
                        let id = match state.cards.get(&key) {
                            Some(id) => id.clone(),
                            None => {
                                let id = state.new_id();
                                state.cards.insert(key, id.clone());
                                id
                            }
                        };
                        return Ok(Some(json!({"elicitation_id":id})));
                    }
                };
                let id = match state.asks.get(&key) {
                    Some(id) => id.clone(),
                    None => {
                        let id = state.new_id();
                        state.asks.insert(key, id.clone());
                        id
                    }
                };
                Ok(Some(json!({"elicitation_id":id})))
            }
            "consent.get" => {
                let id = params["elicitation_id"].as_str().unwrap();
                Ok(state.answers.get(id).cloned().or_else(|| {
                    state
                        .sandbox_requests
                        .contains_key(id)
                        .then(|| state.sandbox_record(id, "pending", None))
                }))
            }
            "consent.await" => {
                if let Some(error) = state.await_errors.pop_front() {
                    return Err(error);
                }
                let id = params["elicitation_id"].as_str().unwrap();
                if state.cards.values().any(|card| card == id) {
                    return Err(fake_refusal(
                        "access_informational",
                        "informational cards cannot be awaited",
                    ));
                }
                assert!(params["timeout_ms"].as_u64().unwrap() <= 120_000);
                if let Some(answer) = state.answers.get(id) {
                    return Ok(Some(answer.clone()));
                }
                if state.withdrawn.contains(id) {
                    if id.starts_with("el_") {
                        return Ok(Some(state.sandbox_record(id, "withdrawn", None)));
                    }
                    return Ok(Some(
                        json!({"state":"refused:access_withdrawn","outcome":"access_withdrawn","code":"access_withdrawn"}),
                    ));
                }
                Ok(None)
            }
            "consent.withdraw" => {
                if let Some(id) = params["elicitation_id"].as_str() {
                    state.cards.retain(|_, card| card != id);
                    // Withdrawing an already-settled ask returns its recorded
                    // outcome (the race guard); only a still-open ask settles
                    // as withdrawn, matching Cingulate's settled-withdraw reply.
                    if let Some(answer) = state.answers.get(id).cloned() {
                        return Ok(Some(answer));
                    }
                    if id.starts_with("el_") {
                        let record = state.sandbox_record(id, "withdrawn", None);
                        state.withdrawn.insert(id.to_string());
                        return Ok(Some(record));
                    }
                    state.withdrawn.insert(id.to_string());
                }
                Ok(Some(
                    json!({"state":"refused:access_withdrawn","outcome":"access_withdrawn","code":"access_withdrawn"}),
                ))
            }
            "consent.report_execution" => {
                self.execution_reported.notify_one();
                if let Some(code) = state.report_refusal.clone() {
                    return Err(fake_refusal(&code, "execution report refused"));
                }
                let id = params["elicitation_id"].as_str().unwrap();
                let mut record = state
                    .answers
                    .get(id)
                    .cloned()
                    .unwrap_or_else(|| state.sandbox_record(id, "answered", Some("run_once")));
                record["execution"] = params["execution"].clone();
                Ok(Some(record))
            }
            _ => Ok(Some(
                json!({"state": "refused:access_withdrawn", "outcome": "access_withdrawn", "code": "access_withdrawn"}),
            )),
        }
    }
}

fn interrupt_awaits(fake: &FakeCingulate) {
    fake.state.lock().unwrap().await_errors.extend([
        ConsentError::Unavailable("transport closed".into()),
        fake_refusal("cancelled", "Approvals restarted"),
    ]);
}

fn assert_retried_card(fake: &FakeCingulate, id: &str) {
    assert_eq!(fake.calls("consent.request").len(), 1);
    let awaits = fake.calls("consent.await");
    assert_eq!(awaits.len(), 3, "{awaits:?}");
    assert!(awaits.iter().all(|call| call["elicitation_id"] == id));
    assert!(fake.calls("consent.withdraw").is_empty());
}

#[tokio::test]
async fn consent_restart_file_card_keeps_waiting_on_the_same_id() {
    let _lock = CONSENT_TEST_LOCK.lock().await;
    let f = fixture(FakeCingulate::up());
    interrupt_awaits(&f.fake);
    let replies = f
        .send_read(&f.worker, &f.head_root.join("shared.txt"), 7)
        .await;
    let reply = receive_tool_reply(replies);
    tokio::pin!(reply);
    let card = tokio::select! {
        card = sandbox_escape_tests::wait_for_request(&f.fake) => card,
        early = &mut reply => panic!("the read ended before filing: {early}"),
    };
    let key = card["call_key"].as_str().unwrap();
    f.fake.answer(
        key,
        json!({"state":"settled", "outcome":"allow_once", "answered_by":"user"}),
    );
    let reply = reply.await;
    assert!(text(&reply).contains("head-owned contents"), "{reply}");
    let id = f.fake.state.lock().unwrap().asks[key].clone();
    assert_retried_card(&f.fake, &id);
}

struct SharedFake(Arc<FakeCingulate>);

// Delay only terminal answers, after receipt by the fake and before application.
const ANSWER_APPLICATION_DELAY: Duration = Duration::ZERO;

impl ConsentTransport for SharedFake {
    fn supports_folder_choice(
        &self,
        _: Duration,
    ) -> aft_subc::testing::consent::presence::CapabilityFuture {
        let advertised = self.0.state.lock().unwrap().folder_choice;
        Box::pin(async move { advertised })
    }

    #[cfg(unix)]
    fn sandbox_escape_always(&self) -> std::pin::Pin<Box<dyn Future<Output = bool> + Send>> {
        let advertised = self.0.state.lock().unwrap().sandbox_escape_always;
        Box::pin(async move { advertised })
    }

    fn sandbox_escape_partly_read(&self) -> std::pin::Pin<Box<dyn Future<Output = bool> + Send>> {
        let advertised = self.0.state.lock().unwrap().sandbox_escape_partly_read;
        Box::pin(async move { advertised })
    }

    fn sandbox_escape_command_note(&self) -> std::pin::Pin<Box<dyn Future<Output = bool> + Send>> {
        let advertised = self.0.state.lock().unwrap().sandbox_escape_command_note;
        Box::pin(async move { advertised })
    }

    fn call(&self, call: ConsentCall) -> ConsentFuture {
        let fake = Arc::clone(&self.0);
        Box::pin(async move {
            // Go through the real envelope encoder and decoder on both sides.
            let sent: Value = serde_json::from_slice(&encode(call.method, &call.params)?).unwrap();
            let params = sent["params"].clone();
            if call.method == "consent.request" {
                fake.state
                    .lock()
                    .unwrap()
                    .filing_scopes
                    .push(call.scope.clone());
            }
            if call.method == "consent.request"
                && std::env::var_os("AFT_TEST_TRACE_CONSENT_REQUESTS").is_some()
            {
                let attempt = fake
                    .calls("consent.request")
                    .iter()
                    .filter(|request| request["call_key"] == params["call_key"])
                    .count()
                    + 1;
                eprintln!(
                    "consent.request attempt={attempt} scope={} body={params}",
                    json!(call.scope)
                );
            }
            let wait = Duration::from_millis(params["timeout_ms"].as_u64().unwrap_or(0));
            let end = Instant::now() + wait.min(call.timeout);
            let result = loop {
                if let Some(reply) = fake.reply(call.method, &params)? {
                    break reply;
                }
                // An open ask long-polls until it settles or the wait ends.
                fake.state.lock().unwrap().calls.pop();
                if Instant::now() >= end {
                    let id = params["elicitation_id"].as_str().unwrap_or_default();
                    if id.starts_with("el_") {
                        break fake
                            .state
                            .lock()
                            .unwrap()
                            .sandbox_record(id, "pending", None);
                    }
                    break json!({"state": "pending:head"});
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            };
            if call.method == "consent.report_execution" {
                let release = fake.release_execution_report.lock().unwrap().clone();
                if let Some(release) = release {
                    release.notified().await;
                }
            }
            if call.method == "consent.await"
                && matches!(decode_record(&result), Ok(settled) if settled != Settlement::Pending)
            {
                tokio::time::sleep(ANSWER_APPLICATION_DELAY).await;
            }
            decode_result(&serde_json::to_vec(&json!({ "result": result })).unwrap())
        })
    }
}

fn stamp(name: &str, kind: &str, parent: Option<&str>) -> subc_protocol::scope::ScopeStamp {
    serde_json::from_value(json!({
        "owner": {"kind": "reserved", "module_id": "prefrontal"},
        "ref": name,
        "scope_epoch": 7,
        "kind": kind,
        "parent": parent.map(|parent| json!({
            "owner": {"kind": "reserved", "module_id": "prefrontal"},
            "ref": parent,
            "scope_epoch": 7,
        })),
        "owner_authorized": true,
    }))
    .unwrap()
}

fn identity(root: &Path, scope: Option<subc_protocol::scope::ScopeStamp>) -> RouteIdentity {
    let session = scope
        .as_ref()
        .map_or("standalone".to_string(), |stamp| stamp.scope_ref.clone());
    RouteIdentity::new(Arc::new(RouteIdentityData {
        output_scope: Default::default(),
        root: ProjectRootId::from_path(root).unwrap(),
        project_root: root.into(),
        harness: "runner".into(),
        session: session.clone(),
        role: tool_provider::RouteRole::ToolProviderV1,
        trust: BindTrust::FirstParty,
        spawn_principal: AuthenticatedPrincipal::RouteBind {
            trust: PrincipalTrust::FirstParty,
            route_channel: 41,
            route_epoch: 1,
            project_root: root.into(),
            harness: "runner".into(),
            session_id: session,
            principal_id: Some("reserved:broca".into()),
        },
        consumer_elicitation_capable: false,
        held_reply: false,
        held_update: false,
        call_keepalive: false,
        call_yield: false,
        held_release: false,
        tool_result_body: false,
        disabled_tools: Arc::new(vec![]),
        scope,
        call_mode: subc_protocol::call_mode::CallMode::Classic,
        run_scope: OnceLock::new(),
        made_tool_call: AtomicBool::new(false),
        run_owner: None,
    }))
}
struct Fixture {
    dir: tempfile::TempDir,
    head_root: PathBuf,
    ctx: Arc<AppContext>,
    executor: Arc<Executor>,
    head: RouteIdentity,
    worker: RouteIdentity,
    active: ActiveToolCalls,
    connection_cancel: PersistentCancelSignal,
    fake: Arc<FakeCingulate>,
    metrics: StdMutex<HashMap<u64, Arc<DispatchPathMetrics>>>,
    deadlines: StdMutex<HashMap<u64, u64>>,
    production_os_access_cap: bool,
    _directory_scope_probe_budget: Option<DirectoryScopeProbeBudgetOverride>,
}

// Some macOS runners put TMPDIR in a system tree that only permits file grants.
fn fixture_dir() -> tempfile::TempDir {
    tempfile::tempdir_in(test_home()).unwrap()
}

fn fixture(fake: Arc<FakeCingulate>) -> Fixture {
    fixture_in(fake, fixture_dir())
}

fn fixture_in(fake: Arc<FakeCingulate>, dir: tempfile::TempDir) -> Fixture {
    fixture_with_executor(fake, dir, Arc::new(Executor::new()))
}

fn fixture_with_executor(
    fake: Arc<FakeCingulate>,
    dir: tempfile::TempDir,
    executor: Arc<Executor>,
) -> Fixture {
    fixture_with_worker_directory(fake, dir, executor, "worker")
}

fn fixture_with_worker_directory(
    fake: Arc<FakeCingulate>,
    dir: tempfile::TempDir,
    executor: Arc<Executor>,
    worker_directory: &str,
) -> Fixture {
    let head_root = aft_base::policy_path::policy_path(&dir.path().join("head"));
    let worker_root = aft_base::policy_path::policy_path(&dir.path().join(worker_directory));
    std::fs::create_dir_all(&head_root).unwrap();
    std::fs::create_dir_all(&worker_root).unwrap();
    std::fs::write(head_root.join("shared.txt"), "head-owned contents\n").unwrap();
    std::fs::write(dir.path().join("elsewhere.txt"), "unheld contents\n").unwrap();
    let mut config = aft_base::config::Config::default();
    config.project_root = Some(worker_root.clone());
    config.storage_dir = Some(dir.path().join("store"));
    // A read outside the project is the simplest call that needs a card.
    config.file_access.outside_project = aft_base::config::OutsideProject::Ask;
    let ctx = Arc::new(aft_tools::tools_test_support::test_context(
        Box::new(aft_engine::parser::TreeSitterProvider::new()),
        config,
    ));
    ctx.set_db(Arc::new(aft_engine::db::DbMutex::new(
        aft_engine::db::open(&dir.path().join("store").join("aft.db")).unwrap(),
    )));
    let head = identity(&head_root, Some(stamp("head", "head", None)));
    let worker = identity(&worker_root, Some(stamp("worker", "worker", Some("head"))));
    access_grants::register(&head, &ctx).unwrap();
    access_grants::register(&worker, &ctx).unwrap();
    // These permission-request cases exercise an explicitly selected ask mode,
    // whatever the person's setting is.
    remote_policy::catalog(
        json!({"preset":"head","params":{"mode":"ask"}}),
        &head,
        &ctx,
    )
    .unwrap();
    assert!(executor.register_actor(worker.root.clone(), Arc::clone(&ctx)));
    install_test_transport(Some(Arc::new(SharedFake(Arc::clone(&fake)))));
    Fixture {
        dir,
        head_root,
        ctx,
        executor,
        head,
        worker,
        active: Arc::default(),
        connection_cancel: PersistentCancelSignal::new(),
        fake,
        metrics: StdMutex::default(),
        deadlines: StdMutex::default(),
        production_os_access_cap: false,
        // A permission reply can probe the parent directory under a separate
        // deadline. Keep that probe from masking the policy decision on slow CI.
        _directory_scope_probe_budget: Some(DirectoryScopeProbeBudgetOverride::generous()),
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        install_test_transport(None);
        set_hold_budget_for_test(None);
        SETTLED_WAIT_OVERRIDE_MS.store(0, Ordering::SeqCst);
    }
}
fn read_dispatch(request: RawRequest, ctx: &AppContext) -> Response {
    aft_tools::commands::read::handle_read(&request, ctx)
}

fn scope_dispatch(request: RawRequest, ctx: &AppContext) -> Response {
    match request.command.as_str() {
        "read" => read_dispatch(request, ctx),
        "grep" => aft_tools::commands::grep::handle_grep(&request, ctx),
        "glob" => aft_tools::commands::glob::handle_glob(&request, ctx),
        "outline" => aft_tools::commands::outline::handle_outline(&request, ctx),
        "zoom" => aft_tools::commands::zoom::handle_zoom(&request, ctx),
        "write" => aft_tools::commands::write::handle_write(&request, ctx),
        other => panic!("unexpected scope test command: {other}"),
    }
}
fn glob_dispatch(request: RawRequest, ctx: &AppContext) -> Response {
    aft_tools::commands::glob::handle_glob(&request, ctx)
}

fn grep_dispatch(request: RawRequest, ctx: &AppContext) -> Response {
    aft_tools::commands::grep::handle_grep(&request, ctx)
}

fn aft_search_dispatch(request: RawRequest, ctx: &AppContext) -> Response {
    aft_tools::commands::semantic_search::handle_semantic_search(&request, ctx)
}

fn head_root_search_preflight(request: RawRequest, ctx: &AppContext) -> Response {
    // Exercise the shared path gate without scanning the host's entire root.
    match ctx.validate_search_path(
        &request.id,
        "head",
        Path::new("/"),
        aft_engine::context::WorkerSearchTool::AftSearch,
    ) {
        Ok(_) => Response::success(&request.id, json!({})),
        Err(response) => response,
    }
}

fn ast_search_dispatch(request: RawRequest, ctx: &AppContext) -> Response {
    aft_tools::commands::ast_search::handle_ast_search(&request, ctx)
}

impl Fixture {
    #[cfg(unix)]
    fn with_production_directory_scope_probe_budget(mut self) -> Self {
        drop(self._directory_scope_probe_budget.take());
        self
    }

    fn with_production_os_access_cap(mut self) -> Self {
        self.production_os_access_cap = true;
        self
    }

    /// Send one `read` tool call on `identity`'s route and return the reply body.
    async fn read(&self, identity: &RouteIdentity, path: &Path, corr: u64) -> Value {
        receive_tool_reply(self.send_read(identity, path, corr).await).await
    }

    async fn retry_answered_read(
        &self,
        identity: &RouteIdentity,
        path: &Path,
        mut reply: Value,
        first_retry_corr: u64,
    ) -> Value {
        let before = self.fake.calls("consent.request").len();
        for corr in first_retry_corr..first_retry_corr + 20 {
            if code(&reply) != "access_retry" {
                return reply;
            }
            // Retry the same read with a fresh frame ID, without another answer.
            tokio::time::sleep(Duration::from_millis(10)).await;
            reply = self.read(identity, path, corr).await;
            let requests = self.fake.calls("consent.request");
            assert_eq!(
                requests.len(),
                before,
                "retry for {path:?} sent another consent.request: {requests:?}"
            );
        }
        assert_ne!(
            code(&reply),
            "access_retry",
            "answer for {path:?} not applied after 20 retries: {reply}"
        );
        reply
    }

    async fn send_read(
        &self,
        identity: &RouteIdentity,
        path: &Path,
        corr: u64,
    ) -> mpsc::Receiver<WriterFrame> {
        self.send_with(identity, path, corr, read_dispatch).await
    }

    async fn send_with(
        &self,
        identity: &RouteIdentity,
        path: &Path,
        corr: u64,
        dispatch: DispatchFn,
    ) -> mpsc::Receiver<WriterFrame> {
        self.send_tool(identity, "read", json!({"filePath": path}), corr, dispatch)
            .await
    }

    async fn tool(&self, name: &str, arguments: Value, corr: u64) -> Value {
        self.checkout_tool(&self.worker, name, arguments, corr, scope_dispatch)
            .await
    }
    async fn checkout_tool(
        &self,
        identity: &RouteIdentity,
        name: &str,
        arguments: Value,
        corr: u64,
        dispatch: DispatchFn,
    ) -> Value {
        receive_tool_reply(
            self.send_tool(identity, name, arguments, corr, dispatch)
                .await,
        )
        .await
    }

    async fn send_tool(
        &self,
        identity: &RouteIdentity,
        name: &str,
        arguments: Value,
        corr: u64,
        dispatch: DispatchFn,
    ) -> mpsc::Receiver<WriterFrame> {
        self.send_tool_with_writer(identity, name, arguments, corr, dispatch)
            .await
            .1
    }

    async fn send_tool_with_writer(
        &self,
        identity: &RouteIdentity,
        name: &str,
        arguments: Value,
        corr: u64,
        dispatch: DispatchFn,
    ) -> (WriterSender, mpsc::Receiver<WriterFrame>) {
        self.send_tool_options(identity, name, arguments, corr, dispatch, false, None)
            .await
    }

    async fn send_tool_options(
        &self,
        identity: &RouteIdentity,
        name: &str,
        arguments: Value,
        corr: u64,
        dispatch: DispatchFn,
        preview: bool,
        preset: Option<&str>,
    ) -> (WriterSender, mpsc::Receiver<WriterFrame>) {
        // Keep the frame handler's large future off the test thread's stack
        // when wrapping it in the task-local budget scope.
        let call = Box::pin(
            self.send_tool_request(identity, name, arguments, corr, dispatch, preview, preset),
        );
        if self.production_os_access_cap {
            call.await
        } else {
            crate::fixture_io::tool(call).await
        }
    }

    async fn send_tool_request(
        &self,
        identity: &RouteIdentity,
        name: &str,
        arguments: Value,
        corr: u64,
        dispatch: DispatchFn,
        preview: bool,
        preset: Option<&str>,
    ) -> (WriterSender, mpsc::Receiver<WriterFrame>) {
        if self.executor.actor_context(&identity.root).is_none() {
            self.executor
                .register_actor(identity.root.clone(), Arc::clone(&self.ctx));
        }
        let routes = HashMap::from([(route_key(41, 1), identity.clone())]);
        let mut body = json!({
            "name": name,
            "preset": if identity.run_owner.as_ref().is_some_and(|owner| matches!(owner.kind, aft_subc::testing::codemode::RunKind::Agent { .. })) || identity.scope.as_ref().is_some_and(|s| s.kind == subc_protocol::scope::ScopeKind::Head) { "head" } else { "worker" },
            "arguments": aft_subc::testing::shell_fixture_arguments(name, arguments),
        });
        if let Some(preset) = preset {
            body["preset"] = json!(preset);
        }
        if preview {
            body["preview"] = json!(true);
        }
        if let Some(deadline) = self.deadlines.lock().unwrap().get(&corr) {
            body["deadline_ms"] = json!(deadline);
        }
        if identity.run_owner.is_some()
            && !matches!(name, "tool.withdraw" | "late_results" | "late_results.ack")
        {
            body["call_key"] = json!(format!("program-{corr}"));
        }
        let frame = Frame::build(
            FrameType::Request,
            control_flags(),
            41,
            1,
            corr,
            serde_json::to_vec(&body).unwrap(),
        )
        .unwrap();
        let (writer, replies) = mpsc::channel(8);
        let (bash_tx, mut bash_rx) = mpsc::channel(8);
        let (touch_tx, _touch_rx) = mpsc::channel(8);
        let (entries, _deferred_rx) = mpsc::unbounded_channel();
        let deferred_tx = DeferredResponseSender {
            entries,
            wake: aft_base::pending_response::DeferredResponseWake::default(),
        };
        // As on the frame loop, a scoped worker's saved confinement is read
        // off the loop first when memory cannot answer for it.
        let decoded = DecodedFrame {
            parsed_body: Default::default(),
            confinement: None,
            launch_restore: None,
            codemode_policies: None,
            frame,
            phase_trace: PhaseTrace::new(Instant::now()),
        };
        let mut waits = aft_subc::testing::persistence::DatabaseWaits::default();
        let decoded = match waits.read_confinement(decoded, &routes, &self.executor) {
            Ok(()) => waits.next().await,
            Err(decoded) => decoded,
        };
        let metrics = Arc::new(DispatchPathMetrics::new());
        self.metrics.lock().unwrap().insert(corr, metrics.clone());
        let (edge, mut ready) = tool_provider::LedgerEdge::new();
        let writer = if identity.run_owner.is_some() {
            edge.proxy(writer, self.executor.clone(), metrics.clone()).0
        } else {
            writer
        };
        let decoded = if identity.run_owner.is_some() {
            match edge.defer(decoded, &routes, &self.executor, &writer, &metrics) {
                Ok(()) => {
                    if matches!(name, "tool.withdraw" | "late_results" | "late_results.ack") {
                        return (writer, replies);
                    }
                    ready.recv().await.expect("keyed program is admitted")
                }
                Err(decoded) => decoded,
            }
        } else {
            decoded
        };
        let frame = decoded.frame;
        let shutdown = Arc::new(Notify::new());
        let mut live_roots = HashMap::new();
        let mut route_bash_cancels = HashMap::new();
        handle_tool_call(
            &writer,
            &frame,
            None,
            decoded.confinement,
            decoded.phase_trace,
            &routes,
            &HashMap::new(),
            &ReclaimedRoutes::default(),
            &mut live_roots,
            &self.executor,
            &self.active,
            &Arc::new(PendingDeferredSetups::default()),
            &shutdown,
            &self.connection_cancel,
            &bash_tx,
            &touch_tx,
            &metrics,
            &mut route_bash_cancels,
            &mut HashMap::new(),
            &mut 1,
            &mut HashMap::new(),
            &mut HashMap::new(),
            &mut HashMap::new(),
            &mut HashMap::new(),
            dispatch,
            &deferred_tx,
            false,
            1024 * 1024,
            &drain::ModuleDrainWindow::default(),
            None,
        )
        .await
        .unwrap();
        let bash_writer = writer.clone();
        tokio::spawn(async move {
            while let Some(completion) = bash_rx.recv().await {
                bash::handle_bash_deferred_completion(
                    &bash_writer,
                    completion,
                    (&routes, None),
                    &mut live_roots,
                    &mut route_bash_cancels,
                    &shutdown,
                    &metrics,
                )
                .await
                .unwrap();
            }
        });
        (writer, replies)
    }

    fn asks(&self) -> Vec<asks::AskRecord> {
        let db = self.ctx.db().unwrap();
        let conn = db.lock().unwrap();
        asks::for_scope(&conn, &access_grants::scope_key(&self.worker)).unwrap()
    }

    fn worker_grants(&self) -> Vec<AccessGrant> {
        let db = self.ctx.db().unwrap();
        let conn = db.lock().unwrap();
        aft_engine::db::access_grants::list(&conn, &access_grants::scope_key(&self.worker)).unwrap()
    }

    async fn allow_read_scope(&self) {
        set_hold_budget_for_test(Some(Duration::from_millis(100)));
        let target = self.head_root.join("shared.txt");
        let pending = self.read(&self.worker, &target, 201).await;
        assert_eq!(code(&pending), "access_pending", "{pending}");
        let request = &self.fake.calls("consent.request")[0];
        self.fake.answer(
            request["call_key"].as_str().unwrap(),
            json!({"state":"settled", "outcome":"allow_scope", "answered_by":"user"}),
        );
        let allowed = self.settled_read(&self.worker, &target, 202).await;
        assert!(text(&allowed).contains("head-owned contents"), "{allowed}");
    }

    async fn settled_read(&self, identity: &RouteIdentity, path: &Path, corr: u64) -> Value {
        self.settled_reply(self.send_read(identity, path, corr))
            .await
    }

    async fn settled_reply(
        &self,
        send: impl Future<Output = mpsc::Receiver<WriterFrame>>,
    ) -> Value {
        // The short budget parks unanswered calls, not local answer application.
        set_hold_budget_for_test(None);
        let received = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        install_test_transport(Some(Arc::new(ReceiptGate {
            fake: Arc::clone(&self.fake),
            received: Arc::clone(&received),
            release: Arc::clone(&release),
        })));
        let mut replies = send.await;
        // The receipt callback applies grants or discards declined asks before
        // this signal. Merely storing an answer in the fake is not sufficient.
        let applied = tokio::time::timeout(Duration::from_secs(30), received.notified()).await;
        release.notify_one();
        applied.expect("the settled answer is applied before continuing");
        let allowed = tokio::time::timeout(Duration::from_secs(30), replies.recv())
            .await
            .expect("the approved read ends with one terminal frame")
            .expect("writer stays open");
        let allowed = serde_json::from_slice(&allowed.body).unwrap();
        install_test_transport(Some(Arc::new(SharedFake(Arc::clone(&self.fake)))));
        set_hold_budget_for_test(Some(Duration::from_millis(100)));
        allowed
    }
}

#[cfg(unix)]
#[path = "consent_rust_sources_tests.rs"]
mod rust_sources;

async fn receive_tool_reply(mut replies: mpsc::Receiver<WriterFrame>) -> Value {
    let reply = tokio::time::timeout(Duration::from_secs(30), replies.recv())
        .await
        .expect("the call ends with one terminal frame")
        .expect("writer stays open");
    serde_json::from_slice(&reply.body).unwrap()
}

fn code(reply: &Value) -> &str {
    reply["structuredContent"]["code"].as_str().unwrap_or("")
}

#[tokio::test]
async fn occipital_outside_read_refuses_without_any_permission_ask() {
    let _lock = CONSENT_TEST_LOCK.lock().await;
    let f = fixture(FakeCingulate::up());
    let carrier = |role| {
        let mut carrier = identity(&f.worker.project_root, f.worker.scope.clone());
        let data = Arc::get_mut(&mut carrier.0).unwrap();
        data.role = role;
        if let AuthenticatedPrincipal::RouteBind { principal_id, .. } = &mut data.spawn_principal {
            *principal_id = Some("reserved:occipital".into());
        }
        data.consumer_elicitation_capable = true;
        carrier
    };
    let target = f.head_root.join("shared.txt");
    let v1 = carrier(tool_provider::RouteRole::ToolProviderV1);
    let missing_operation = f.read(&v1, &target, 800).await;
    assert_eq!(
        missing_operation,
        json!({
            "content":[{"type":"text", "text":"rich_ui_op_malformed"}], "isError":true,
            "structuredContent":{"success":false,"code":"rich_ui_op_malformed", "message":"A versioned rich UI operation is required."}
        })
    );

    // V1 requests missing an operation marker never reach filesystem policy.
    // Use the older request format to exercise the read's outside-root refusal
    // and in-root success independently of operation admission.
    let carrier = carrier(tool_provider::RouteRole::Legacy);
    assert!(matches!(
        aft_subc::testing::access_grants::ask_route(&carrier),
        aft_engine::access_policy::AskRoute::Deny
    ));
    let denied = f.read(&carrier, &target, 801).await;
    assert_eq!(denied["isError"], true, "{denied}");
    assert!(!text(&denied).contains("head-owned contents"), "{denied}");
    assert_eq!(code(&denied), "path_outside_root", "{denied}");
    assert!(f.fake.calls("consent.request").is_empty());
    assert!(f.asks().is_empty());
    assert!(f.worker_grants().is_empty());
    assert!(!text(&denied).contains("permission_required"), "{denied}");

    std::fs::write(carrier.project_root.join("local.txt"), "local-read-marker").unwrap();
    let local = f
        .read(&carrier, &carrier.project_root.join("local.txt"), 802)
        .await;
    assert_eq!(local["isError"], false, "{local}");
    assert!(text(&local).contains("local-read-marker"), "{local}");
}

#[tokio::test]
async fn consent_nonhost_carrier_cannot_save_agent_scope_grants() {
    let _lock = CONSENT_TEST_LOCK.lock().await;
    let f = fixture(FakeCingulate::up());
    let grant = AccessGrant {
        path: f.head_root.join("shared.txt"),
        kind: GrantKind::File,
        operation: AccessOperation::Read,
    };
    let db = f.ctx.db().unwrap();
    aft_engine::db::access_grants::insert(
        &db.lock().unwrap(),
        &access_grants::scope_key(&f.worker),
        &grant,
    )
    .unwrap();
    let arguments = json!({"path": grant.path});
    for principal in [
        "reserved:unrecognized-carrier",
        "reserved:occipital",
        "reserved:basal",
    ] {
        let mut carrier = identity(&f.worker.project_root, f.worker.scope.clone());
        let data = Arc::get_mut(&mut carrier.0).unwrap();
        if let AuthenticatedPrincipal::RouteBind { principal_id, .. } = &mut data.spawn_principal {
            *principal_id = Some(principal.into());
        }
        if principal == "reserved:basal" {
            let scope = data.scope.as_mut().unwrap();
            scope.kind = subc_protocol::scope::ScopeKind::Ephemeral;
            scope.attributes.flow_id = Some("flow-target-lease".into());
        }
        let call = HeldCall {
            reply_deadline: Instant::now() + Duration::from_secs(5),
            identity: carrier.clone(),
            tool: "read".into(),
            arguments: arguments.clone(),
            request_id: "nonhost-consent".into(),
            executor: f.executor.clone(),
            route: RouteChannel {
                channel: 41,
                epoch: 1,
            },
            corr: 803,
            active: f.active.clone(),
            connection_cancel: f.connection_cancel.clone(),
            drain: drain::ModuleDrainWindow::default(),
            ledger_key: None,
            shell_claim: None,
        };
        let mut first = Response::error(
            "nonhost-consent",
            aft_engine::access_policy::ACCESS_ASK_REQUIRED,
            "approval required",
        );
        first.data["ask"] = serde_json::to_value(&grant).unwrap();
        let (refusal, _) = tokio::time::timeout(
            Duration::from_secs(30),
            run_with_consent(call, (first, String::new()), |_, _| async {
                panic!("carrier must not rerun")
            }),
        )
        .await
        .unwrap()
        .unwrap();
        assert!(!refusal.success);
        assert_eq!(refusal.data["code"], "path_outside_root");
        assert!(
            prepare(&db, &f.ctx, &carrier, "read", &arguments, &grant, &grant, None, false)
                .is_err()
        );
        assert!(f.asks().is_empty());
        assert!(f.fake.calls("consent.request").is_empty());
        let Prep::Ask(prep) = prepare(
            &db, &f.ctx, &f.worker, "read", &arguments, &grant, &grant, None, false,
        )
        .unwrap() else {
            panic!("host must be able to prepare a consent card");
        };
        assert!(apply_allow(
            &db,
            &f.ctx,
            &carrier,
            &prep.key,
            &prep.call_key,
            "carrier",
            &Permission::File(grant.clone()),
            None,
            true,
            true,
        )
        .is_err());
        asks::discard(&db.lock().unwrap(), &prep.key).unwrap();
    }
    assert_eq!(f.worker_grants().len(), 1);
}

#[tokio::test]
async fn consent_qualifying_hosts_and_codemode_runs_can_save_scope_grants() {
    let _lock = CONSENT_TEST_LOCK.lock().await;
    let f = fixture(FakeCingulate::up());
    let mut direct = identity(&f.head.project_root, f.head.scope.clone());
    if let AuthenticatedPrincipal::RouteBind { principal_id, .. } =
        &mut Arc::get_mut(&mut direct.0).unwrap().spawn_principal
    {
        *principal_id = Some("direct".into());
    }
    let mut routes = vec![direct, f.worker.clone()];
    for (parent, worker) in [(&f.head, false), (&f.worker, true)] {
        let run_id = if worker { "save-worker" } else { "save-head" };
        let mut run = identity(
            &parent.project_root,
            Some(stamp(
                &format!("codemode/{run_id}"),
                "ephemeral",
                Some(&parent.scope.as_ref().unwrap().scope_ref),
            )),
        );
        let data = Arc::get_mut(&mut run.0).unwrap();
        let scope = data.scope.as_mut().unwrap();
        scope.attributes.run_id = Some(run_id.into());
        scope.attributes.agent_id = (!worker).then(|| "head".into());
        scope.attributes.on_behalf_of_agent = worker.then(|| "head".into());
        let mut run_principal = parent.spawn_principal.clone();
        if let AuthenticatedPrincipal::RouteBind { principal_id, .. } = &mut run_principal {
            *principal_id = Some("reserved:basal".into());
        }
        data.run_owner = Some(Arc::new(codemode::RunOwner {
            kind: if worker {
                codemode::RunKind::Worker {
                    on_behalf_of_agent: "head".into(),
                }
            } else {
                codemode::RunKind::Agent {
                    agent_id: "head".into(),
                }
            },
            run_id: run_id.into(),
            task_identity: None,
            owner_route: parent.clone(),
            owner_route_channel: Some(RouteChannel {
                channel: 41,
                epoch: 1,
            }),
            run_route: RouteChannel {
                channel: 42,
                epoch: 1,
            },
            run_principal,
        }));
        access_grants::register(&run, &f.ctx).unwrap();
        routes.push(run);
    }
    let db = f.ctx.db().unwrap();
    for (index, route) in routes.iter().enumerate() {
        let outside = f.dir.path().join(format!("consent-outside-{index}.txt"));
        std::fs::write(&outside, "consent scope grant").unwrap();
        let grant = AccessGrant {
            path: aft_base::policy_path::policy_path(&outside),
            kind: GrantKind::File,
            operation: AccessOperation::Read,
        };
        let Prep::Ask(prep) = prepare(
            &db,
            &f.ctx,
            route,
            "read",
            &json!({"path": grant.path}),
            &grant,
            &grant,
            None,
            false,
        )
        .unwrap() else {
            panic!("qualifying route must prepare a card");
        };
        let applied = apply_allow(
            &db,
            &f.ctx,
            route,
            &prep.key,
            &prep.call_key,
            &asks::new_holder(),
            &Permission::File(grant.clone()),
            None,
            true,
            true,
        )
        .unwrap();
        assert!(matches!(applied, Applied::Run(_)));
        assert!(aft_engine::db::access_grants::list(
            &db.lock().unwrap(),
            &access_grants::policy_scope_key(route)
        )
        .unwrap()
        .contains(&grant));
        let source: String = db
            .lock()
            .unwrap()
            .query_row(
                "SELECT source FROM access_grants WHERE path=?1",
                [grant.path.to_string_lossy()],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(source, "person");
    }
}

fn text(reply: &Value) -> String {
    reply["content"]
        .as_array()
        .map(|items| {
            items
                .iter()
                .filter_map(|item| item["text"].as_str())
                .collect::<Vec<_>>()
                .join("\n")
        })
        .unwrap_or_default()
}

async fn wait_for(mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(15);
    while !done() {
        assert!(Instant::now() < deadline, "condition not reached in time");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

#[cfg(unix)]
#[tokio::test]
async fn consent_parked_ask_only_scope_goodbye_ended_withdraws_and_refuses_retry() {
    let _lock = CONSENT_TEST_LOCK.lock().await;
    let mut f = fixture(FakeCingulate::up());
    set_hold_budget_for_test(Some(Duration::from_millis(300)));
    Arc::get_mut(&mut f.worker.0).unwrap().call_mode = subc_protocol::call_mode::CallMode::Codemode;
    let stamp = f.worker.scope.clone().unwrap();
    let target = f.head_root.join("shared.txt");
    let (writer, mut controls) = mpsc::channel(8);
    let pending = aft_subc::testing::readiness::PendingControlReplies::default();
    let control = Arc::new(aft_subc::testing::readiness::DaemonControl::new(
        writer,
        Arc::new(DispatchPathMetrics::new()),
        PROTOCOL_VERSION,
        vec![],
        pending.clone(),
        HELLO_CORR + 1,
    ));
    let scopes = Arc::new(aft_subc::testing::run_scope::RunScopes::new(
        control.clone(),
    ));
    scopes.bind(&f.worker).unwrap();
    let request = |corr| DecodedFrame {
        frame: Frame::build(
            FrameType::Request,
            control_flags(),
            41,
            1,
            corr,
            serde_json::to_vec(
                &json!({"name":"read", "preset":"worker", "arguments":{"filePath":target}}),
            )
            .unwrap(),
        )
        .unwrap(),
        phase_trace: PhaseTrace::new(Instant::now()),
        parsed_body: Default::default(),
        confinement: None,
        launch_restore: None,
        codemode_policies: None,
    };
    let reply = |corr, status| {
        let live = status == subc_protocol::scope::ScopeStatus::Live;
        let body = subc_protocol::session::ModuleControlResponseToModule::ScopeDescribe {
            status,
            scope_epoch: Some(stamp.scope_epoch),
            daemon_incarnation: "consent-test".into(),
            owner_synced: true,
            owner_configured: true,
            scope: live.then(|| stamp.clone()),
        };
        Frame::build(
            FrameType::Response,
            control_flags(),
            0,
            0,
            corr,
            serde_json::to_vec(&body).unwrap(),
        )
        .unwrap()
    };
    let (ready, mut ready_rx) = mpsc::unbounded_channel();
    let before_park =
        aft_subc::testing::scope_watch::revision(aft_subc::testing::scope_watch::Source::Parked);
    let held = f.read(&f.worker, &target, 7).await;
    assert_eq!(code(&held), "access_pending", "{held}");
    assert_eq!(f.asks().len(), 1);
    assert_eq!(scopes.parked_scopes().len(), 1);
    assert!(
        aft_subc::testing::scope_watch::revision(aft_subc::testing::scope_watch::Source::Parked)
            > before_park
    );
    assert!(f.ctx.bash_background().live_scope_stamps().is_empty());

    let (describes, mut ended, worker) =
        aft_subc::testing::scope_describe::start(control, f.executor.clone(), scopes.clone());
    // Goodbye closes the consumer route, but its already-parked ask needs a
    // daemon determination before the run can discard the remaining consent.
    note_route_closed(route_key(41, 1));
    describes.goodbye(stamp.clone());
    let query = tokio::time::timeout(
        Duration::from_secs(30),
        aft_subc::testing::scope_describe::next_fixture_describe(&mut controls, &pending),
    )
    .await
    .expect("parked consent work must trigger scope.describe without a shell task");
    let body: Value = serde_json::from_slice(&query.body).unwrap();
    assert_eq!(body["op"], "scope.describe");
    assert_eq!(body["ref"], stamp.scope_ref);
    assert!(pending.resolve(reply(
        query.header.corr,
        subc_protocol::scope::ScopeStatus::Ended
    )));
    let before_withdraw =
        aft_subc::testing::scope_watch::revision(aft_subc::testing::scope_watch::Source::Parked);
    let confirmed = tokio::time::timeout(Duration::from_secs(30), ended.recv())
        .await
        .unwrap()
        .unwrap();
    scopes.revoke(&confirmed.stamp);
    wait_for(|| !f.fake.calls("consent.withdraw").is_empty() && f.asks().is_empty()).await;
    assert!(f.worker.run_scope.get().unwrap().revoked());
    assert!(scopes.parked_scopes().is_empty());
    assert!(
        aft_subc::testing::scope_watch::revision(aft_subc::testing::scope_watch::Source::Parked)
            > before_withdraw
    );

    // A retry crosses the same run admission seam as a real incoming frame.
    // It must be refused before it can reach the tool or claim an approval.
    assert!(scopes.defer(request(8), &f.worker, &ready).is_ok());
    let refusal = tokio::time::timeout(
        Duration::from_secs(30),
        aft_subc::testing::scope_describe::next_fixture_describe(&mut controls, &pending),
    )
    .await
    .unwrap();
    assert_eq!(refusal.header.corr, 8);
    assert_eq!(refusal.header.ty, FrameType::Error);
    let body: Value = serde_json::from_slice(&refusal.body).unwrap();
    assert_eq!(body["code"], "run_scope_revoked");
    assert!(
        ready_rx.try_recv().is_err(),
        "a revoked retry must not be dispatched"
    );
    assert_eq!(f.fake.calls("consent.request").len(), 1);
    assert!(f.worker_grants().is_empty());
    worker.abort();
}

#[tokio::test]
async fn consent_held_call_becomes_pending_and_retry_runs_after_allow_once() {
    let _lock = CONSENT_TEST_LOCK.lock().await;
    let f = fixture(FakeCingulate::up());
    set_hold_budget_for_test(Some(Duration::from_millis(300)));
    let target = f.head_root.join("shared.txt");

    let held = f.read(&f.worker, &target, 7).await;
    assert_eq!(code(&held), "access_pending", "{held}");
    assert!(text(&held).contains("end your turn") || text(&held).contains("End your turn"));
    assert!(!text(&held).contains("head-owned contents"));
    let requests = f.fake.calls("consent.request");
    assert_eq!(requests.len(), 1);
    let first = &requests[0];
    assert_eq!(first["kind"], "tool_permission");
    assert_eq!(first["operation"], "read");
    assert_eq!(first["head_policy"], "allow");
    assert_eq!(first["paths"][0], json!(target));
    let call_key = first["call_key"].as_str().unwrap().to_string();
    assert_eq!(f.asks().len(), 1, "the open ask is persisted");

    f.fake.answer(
        &call_key,
        json!({"state": "settled", "outcome": "allow_once", "answered_by": "head"}),
    );
    // The retry arrives under a new transport call; it re-sends the original
    // consent call key, gets the same ask, and runs once.
    let allowed = f.settled_read(&f.worker, &target, 8).await;
    assert_ne!(code(&allowed), "access_pending", "{allowed}");
    assert!(text(&allowed).contains("head-owned contents"), "{allowed}");
    let requests = f.fake.calls("consent.request");
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[1]["call_key"], json!(call_key));
    assert!(f.asks().is_empty(), "allow_once is used up by the run");
    assert!(
        f.worker_grants().is_empty(),
        "allow_once installs no standing grant"
    );

    // A later identical call asks again under a new consent call key.
    let again = f.read(&f.worker, &target, 9).await;
    assert_eq!(code(&again), "access_pending", "{again}");
    let requests = f.fake.calls("consent.request");
    assert_eq!(requests.len(), 3);
    assert_ne!(requests[2]["call_key"], json!(call_key));
}

#[tokio::test]
async fn consent_late_folder_approval_covers_a_later_file_without_another_ask() {
    let _lock = CONSENT_TEST_LOCK.lock().await;
    let f = fixture(FakeCingulate::up());
    set_hold_budget_for_test(Some(Duration::from_millis(100)));
    let pending = f.read(&f.worker, &f.head_root, 7).await;
    assert_eq!(code(&pending), "access_pending", "{pending}");
    let asks = f.asks();
    assert_eq!(asks.len(), 1);
    assert_eq!(
        asks[0].pending.as_ref().unwrap().file().unwrap().kind,
        GrantKind::Subtree
    );
    let call_key = asks[0].call_key.as_ref().unwrap();
    f.fake.answer(
        call_key,
        json!({"state":"settled", "outcome":"allow_scope", "answered_by":"head"}),
    );

    let target = f.head_root.join("shared.txt");
    let allowed = f.read(&f.worker, &target, 8).await;
    let allowed = f
        .retry_answered_read(&f.worker, &target, allowed, 1000)
        .await;
    assert!(text(&allowed).contains("head-owned contents"), "{allowed}");
    assert_eq!(f.fake.calls("consent.request").len(), 1);
    assert!(f.asks().is_empty(), "the approved folder ask is settled");
    assert_eq!(f.worker_grants().len(), 1);
    let again = f.read(&f.worker, &f.head_root.join("shared.txt"), 9).await;
    assert!(text(&again).contains("head-owned contents"), "{again}");
    assert_eq!(f.worker_grants().len(), 1, "approval is applied only once");
    assert_eq!(f.fake.calls("consent.request").len(), 1);
}

#[tokio::test]
async fn consent_late_folder_deny_refusal_and_once_grant_no_reusable_access() {
    let _lock = CONSENT_TEST_LOCK.lock().await;
    for outcome in ["deny", "access_withdrawn", "allow_once"] {
        let f = fixture(FakeCingulate::up());
        set_hold_budget_for_test(Some(Duration::from_millis(100)));
        let pending = f.read(&f.worker, &f.head_root, 7).await;
        assert_eq!(code(&pending), "access_pending", "{pending}");
        let request = &f.fake.calls("consent.request")[0];
        f.fake.answer(
            request["call_key"].as_str().unwrap(),
            json!({"state": if outcome == "access_withdrawn" { "refused:access_withdrawn" } else { "settled" }, "outcome":outcome, "answered_by":"head"}),
        );
        let child = f.read(&f.worker, &f.head_root.join("shared.txt"), 8).await;
        assert_eq!(code(&child), "access_pending", "{outcome}: {child}");
        assert!(f.worker_grants().is_empty(), "{outcome}");
        assert_eq!(f.fake.calls("consent.request").len(), 2);
        if outcome == "allow_once" {
            let original = f.settled_read(&f.worker, &f.head_root, 9).await;
            assert!(text(&original).contains("shared.txt"), "{original}");
            assert!(f.worker_grants().is_empty());
        }
    }
}

#[tokio::test]
async fn consent_late_folder_approval_is_confined_to_its_scope_and_epoch() {
    let _lock = CONSENT_TEST_LOCK.lock().await;
    let f = fixture(FakeCingulate::up());
    set_hold_budget_for_test(Some(Duration::from_millis(100)));
    assert_eq!(
        code(&f.read(&f.worker, &f.head_root, 7).await),
        "access_pending"
    );
    let request = &f.fake.calls("consent.request")[0];
    f.fake.answer(
        request["call_key"].as_str().unwrap(),
        json!({"state":"settled", "outcome":"allow_scope", "answered_by":"head"}),
    );
    for (corr, name, epoch) in [(8, "worker", 8), (9, "other-worker", 7)] {
        let mut scope = stamp(name, "worker", Some("head"));
        scope.scope_epoch = epoch;
        let other = identity(&f.worker.project_root, Some(scope));
        access_grants::register(&other, &f.ctx).unwrap();
        let child = f.read(&other, &f.head_root.join("shared.txt"), corr).await;
        assert_eq!(code(&child), "access_pending", "{child}");
        let db = f.ctx.db().unwrap();
        let conn = db.lock().unwrap();
        assert!(
            aft_engine::db::access_grants::list(&conn, &access_grants::scope_key(&other))
                .unwrap()
                .is_empty()
        );
    }
    assert!(f.worker_grants().is_empty());
    let target = f.head_root.join("shared.txt");
    let child = f.read(&f.worker, &target, 10).await;
    let child = f.retry_answered_read(&f.worker, &target, child, 1000).await;
    assert!(text(&child).contains("head-owned contents"), "{child}");
    assert_eq!(f.fake.calls("consent.request").len(), 3);
}

fn reopen_consent_database(f: &Fixture) {
    f.ctx.set_db(Arc::new(aft_engine::db::DbMutex::new(
        aft_engine::db::open(&f.dir.path().join("store").join("aft.db")).unwrap(),
    )));
    let scope = access_grants::scope_key(&f.worker);
    REATTACHED
        .lock()
        .unwrap()
        .remove(&(scope.owner, scope.scope_ref, scope.epoch));
}

#[tokio::test]
async fn consent_late_folder_approval_is_applied_on_restart_without_a_retry() {
    let _lock = CONSENT_TEST_LOCK.lock().await;
    let f = fixture(FakeCingulate::up());
    set_hold_budget_for_test(Some(Duration::from_millis(100)));
    assert_eq!(
        code(&f.read(&f.worker, &f.head_root, 7).await),
        "access_pending"
    );
    let request = &f.fake.calls("consent.request")[0];
    install_test_transport(None);
    f.fake.answer(
        request["call_key"].as_str().unwrap(),
        json!({"state":"settled", "outcome":"allow_scope", "answered_by":"head"}),
    );
    reopen_consent_database(&f);
    install_test_transport(Some(Arc::new(SharedFake(Arc::clone(&f.fake)))));
    reattach(&f.ctx, &f.worker, &tokio::runtime::Handle::current());
    wait_for(|| !f.worker_grants().is_empty() && f.asks().is_empty()).await;
    let requests = f.fake.calls("consent.request");
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[1]["call_key"], request["call_key"]);
    let child = f.read(&f.worker, &f.head_root.join("shared.txt"), 8).await;
    assert!(text(&child).contains("head-owned contents"), "{child}");
    assert_eq!(f.worker_grants().len(), 1);
    assert_eq!(f.fake.calls("consent.request").len(), 2);
}

#[tokio::test]
async fn consent_late_folder_approval_never_grants_an_ended_scope_on_restart() {
    let _lock = CONSENT_TEST_LOCK.lock().await;
    let f = fixture(FakeCingulate::up());
    set_hold_budget_for_test(Some(Duration::from_millis(100)));
    assert_eq!(
        code(&f.read(&f.worker, &f.head_root, 7).await),
        "access_pending"
    );
    let request = &f.fake.calls("consent.request")[0];
    {
        let db = f.ctx.db().unwrap();
        let conn = db.lock().unwrap();
        aft_engine::db::access_grants::end_scope_grants(
            &conn,
            &access_grants::scope_key(&f.worker),
        )
        .unwrap();
    }
    f.fake.answer(
        request["call_key"].as_str().unwrap(),
        json!({"state":"settled", "outcome":"allow_scope", "answered_by":"user"}),
    );
    reopen_consent_database(&f);
    reattach(&f.ctx, &f.worker, &tokio::runtime::Handle::current());
    wait_for(|| f.asks().is_empty()).await;
    assert!(f.worker_grants().is_empty());
}

#[tokio::test]
async fn consent_answer_within_the_budget_runs_the_held_call() {
    let _lock = CONSENT_TEST_LOCK.lock().await;
    let f = fixture(FakeCingulate::up());
    set_hold_budget_for_test(Some(Duration::from_secs(8)));
    let target = f.head_root.join("shared.txt");
    let mut replies = f.send_read(&f.worker, &target, 7).await;
    let fake = Arc::clone(&f.fake);
    wait_for(|| !fake.calls("consent.request").is_empty()).await;
    let call_key = f.fake.calls("consent.request")[0]["call_key"]
        .as_str()
        .unwrap()
        .to_string();
    f.fake.answer(
        &call_key,
        json!({"state": "settled", "outcome": "allow_scope"}),
    );
    let reply = tokio::time::timeout(Duration::from_secs(10), replies.recv())
        .await
        .unwrap()
        .unwrap();
    let reply: Value = serde_json::from_slice(&reply.body).unwrap();
    assert!(text(&reply).contains("head-owned contents"), "{reply}");
    // allow_scope with no answered_by is the head's answer; the head holds the
    // path, so the scope grant is installed on the worker's scope.
    assert_eq!(f.worker_grants().len(), 1);
}

#[cfg(unix)]
#[test]
fn consent_covering_withdraw_log_names_grant_without_raw_path() {
    let grant = AccessGrant {
        path: aft_base::policy_path::policy_path(Path::new("/tmp/scope")),
        kind: GrantKind::Subtree,
        operation: AccessOperation::Read,
    };
    let ((), lines) = aft_engine::logging::capture_log_lines(|| {
        aft_base::log_ctx::with_session(Some("worker".to_string()), || {
            log_covered_withdrawn("worker", "runner", "acc_718", "acc_717", &grant);
        });
    });
    let covered: Vec<_> = lines
        .iter()
        .filter(|line| line.contains("consent covering grant withdrew covered ask"))
        .collect();
    assert_eq!(covered.len(), 1, "{lines:?}");
    let line = covered[0];
    assert!(line.starts_with("INFO "), "{line}");
    assert!(line.contains("ask=acc_718"), "{line}");
    assert!(line.contains("covered_by=acc_717"), "{line}");
    assert!(line.contains("kind=subtree"), "{line}");
    let hash = line.split_once("path_hash=").unwrap().1;
    assert_eq!(hash.len(), 12, "{line}");
    assert!(hash.bytes().all(|byte| byte.is_ascii_hexdigit()), "{line}");
    assert!(!line.contains("/tmp/scope"), "{line}");
}

#[tokio::test]
async fn consent_folder_grant_settles_and_withdraws_covered_sibling() {
    folder_grant_settles_and_withdraws_covered_sibling(false).await;
}

#[cfg(unix)]
#[test]
fn consent_folder_grant_logs_card_withdrawal_separately_from_call_resumption() {
    let grant = Permission::File(AccessGrant {
        path: aft_base::policy_path::policy_path(Path::new("/tmp/scope/a.txt")),
        kind: GrantKind::File,
        operation: AccessOperation::Read,
    });
    let ((), lines) = aft_engine::logging::capture_log_lines(|| {
        log_consent(
            "worker",
            "runner",
            ConsentEvent::Settled(&Settlement::Refused("access_withdrawn".into())),
            "acc_718",
            &grant,
        );
        log_consent(
            "worker",
            "runner",
            ConsentEvent::CoveredByGrant,
            "acc_718",
            &grant,
        );
    });
    assert_eq!(lines.len(), 2, "{lines:?}");
    assert!(
        lines[0].contains("consent answer settled ask=acc_718 outcome=access_withdrawn"),
        "{lines:?}"
    );
    assert!(
        lines[1].contains("consent call resumed ask=acc_718 outcome=covered_by_grant"),
        "{lines:?}"
    );
    assert!(lines.iter().all(|line| !line.contains("/tmp/scope")));
}

#[cfg(unix)]
#[tokio::test]
async fn consent_folder_grant_resumes_all_three_parallel_covered_reads_once() {
    use std::sync::atomic::AtomicUsize;

    static SUCCESSFUL_READS: AtomicUsize = AtomicUsize::new(0);
    fn counted_read(request: RawRequest, ctx: &AppContext) -> Response {
        let response = read_dispatch(request, ctx);
        if response.success {
            SUCCESSFUL_READS.fetch_add(1, Ordering::SeqCst);
        }
        response
    }

    let _lock = CONSENT_TEST_LOCK.lock().await;
    let f = fixture(FakeCingulate::up());
    set_hold_budget_for_test(Some(Duration::from_secs(5)));
    SUCCESSFUL_READS.store(0, Ordering::SeqCst);
    let folder = f.head_root.join("parallel");
    std::fs::create_dir_all(&folder).unwrap();
    let mut reads = Vec::new();
    for (index, name) in ["a.txt", "b.txt", "c.txt", "d.txt"].into_iter().enumerate() {
        let path = folder.join(name);
        let contents = format!("parallel read {name} contents\n");
        std::fs::write(&path, &contents).unwrap();
        let replies = f
            .send_tool(
                &f.worker,
                "read",
                json!({"path": path}),
                910 + index as u64,
                counted_read,
            )
            .await;
        reads.push((contents, replies));
    }
    wait_for(|| {
        f.asks()
            .iter()
            .filter(|ask| ask.elicitation_id.is_some())
            .count()
            == 4
    })
    .await;
    assert_eq!(SUCCESSFUL_READS.load(Ordering::SeqCst), 0);
    let key = call_key_for_file(&f.fake.calls("consent.request"), "a.txt");
    f.fake.answer(
        &key,
        json!({"state":"settled", "outcome":"allow_scope", "answered_by":"user"}),
    );
    for (contents, mut replies) in reads {
        let reply = tokio::time::timeout(Duration::from_secs(30), replies.recv())
            .await
            .expect("every covered read resumes without another answer")
            .expect("writer stays open");
        let value: Value = serde_json::from_slice(&reply.body).unwrap();
        assert!(text(&value).contains(contents.trim()), "{value}");
    }
    assert_eq!(SUCCESSFUL_READS.load(Ordering::SeqCst), 4);
    // Under load a held read can re-send its request while it waits. A re-send
    // carries the same call_key, and Cingulate reuses that card, so count cards
    // by call_key: four reads file four cards, and the grant adds none.
    let requests = f.fake.calls("consent.request");
    let cards: std::collections::BTreeSet<&str> = requests
        .iter()
        .map(|request| request["call_key"].as_str().unwrap())
        .collect();
    assert_eq!(cards.len(), 4, "no second card: {requests:?}");
    assert_eq!(f.fake.calls("consent.withdraw").len(), 3);
    assert_eq!(f.fake.state.lock().unwrap().withdrawn.len(), 3);
    assert!(f.asks().is_empty(), "all four approvals were consumed");
}

#[tokio::test]
async fn consent_folder_grant_recovery_resends_the_unreceipted_sibling_key() {
    folder_grant_settles_and_withdraws_covered_sibling(true).await;
}

fn assert_two_sibling_consent_asks(f: &Fixture, a: &Path, b: &Path) -> Vec<Value> {
    let requests = f.fake.calls("consent.request");
    let mut distinct = HashMap::new();
    for request in &requests {
        let key = request["call_key"].as_str().expect("consent call key");
        if let Some(first) = distinct.insert(key, request) {
            assert_eq!(first, request, "a resend must preserve the entire request");
        }
    }
    assert_eq!(
        distinct.len(),
        2,
        "exactly two distinct asks; consent.request attempts: {requests:#?}"
    );
    for path in [a, b] {
        assert_eq!(
            distinct
                .values()
                .filter(|request| request["paths"] == json!([path]))
                .count(),
            1,
            "each read must have exactly one call key; requests: {requests:#?}"
        );
    }
    assert_eq!(f.fake.state.lock().unwrap().asks.len(), 2, "two user cards");
    requests
}

async fn folder_grant_settles_and_withdraws_covered_sibling(recover_unreceipted: bool) {
    let _lock = CONSENT_TEST_LOCK.lock().await;
    let f = fixture(FakeCingulate::up());
    set_hold_budget_for_test(Some(Duration::from_secs(5)));
    let sub = f.head_root.join("sharedir");
    std::fs::create_dir_all(&sub).unwrap();
    let a = sub.join("a.txt");
    let b = sub.join("b.txt");
    std::fs::write(&a, "a contents\n").unwrap();
    std::fs::write(&b, "b contents\n").unwrap();
    let (mut rx1, mut rx2) = if recover_unreceipted {
        // An ask row is visible before its original waiter registers as live.
        // A sibling arriving in that interval recovers the missing receipt by
        // resending the saved request, not by creating another user card.
        let grant = AccessGrant {
            path: a.clone(),
            kind: GrantKind::File,
            operation: AccessOperation::Read,
        };
        let directory =
            scope_before_db(&grant, Some(subc_protocol::scope::ScopeKind::Worker)).await;
        let identity = f.worker.clone();
        let arguments = json!({"path": a});
        let prepared = with_db_handle(&scope_probe_call(&f, &a), move |db, ctx| {
            prepare(
                db, ctx, &identity, "read", &arguments, &grant, &directory, None, false,
            )
        })
        .await
        .unwrap();
        assert!(matches!(prepared, Prep::Ask(_)));
        assert!(f.asks()[0].elicitation_id.is_none());
        let rx2 = f.send_read(&f.worker, &b, 902).await;
        wait_for(|| f.fake.calls("consent.request").len() == 2).await;
        let rx1 = f
            .send_tool(&f.worker, "read", json!({"path": a}), 901, read_dispatch)
            .await;
        wait_for(|| f.fake.calls("consent.request").len() >= 3).await;
        (rx1, rx2)
    } else {
        let rx1 = f.send_read(&f.worker, &a, 901).await;
        let rx2 = f.send_read(&f.worker, &b, 902).await;
        (rx1, rx2)
    };
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let records = f.asks();
        if records
            .iter()
            .filter(|record| record.elicitation_id.is_some())
            .count()
            == 2
        {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "both elicitation ids were not recorded within 30s; ask records: {records:?}"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    // Recovery can resend a request before its first receipt is recorded.
    // Count user asks by call key, while still rejecting a new key for either
    // file, changed resend parameters, or an ask for an unrelated path.
    let requests = assert_two_sibling_consent_asks(&f, &a, &b);
    if recover_unreceipted {
        assert_eq!(requests.len(), 3, "the missing receipt forces one resend");
    }
    let key1 = call_key_for_file(&requests, "a.txt");
    let before: std::collections::HashSet<String> = f
        .asks()
        .into_iter()
        .filter_map(|record| record.elicitation_id)
        .collect();
    assert_eq!(before.len(), 2);
    f.fake.answer(
        &key1,
        json!({"state": "settled", "outcome": "allow_scope", "answered_by": "user"}),
    );
    let r1 = tokio::time::timeout(Duration::from_secs(30), rx1.recv())
        .await
        .expect("covering call resumes")
        .expect("writer stays open");
    let r2 = tokio::time::timeout(Duration::from_secs(30), rx2.recv())
        .await
        .expect("covered sibling resumes without a second answer")
        .expect("writer stays open");
    let v1: Value = serde_json::from_slice(&r1.body).unwrap();
    let v2: Value = serde_json::from_slice(&r2.body).unwrap();
    assert!(text(&v1).contains("a contents"), "{v1}");
    assert!(text(&v2).contains("b contents"), "{v2}");
    assert_eq!(f.worker_grants().len(), 1);
    let grant = &f.worker_grants()[0];
    assert_eq!(grant.kind, GrantKind::Subtree);
    let withdraws = f.fake.calls("consent.withdraw");
    assert_eq!(
        withdraws.len(),
        1,
        "one covered card is withdrawn {withdraws:?}"
    );
    let withdrawn = withdraws[0]["elicitation_id"].as_str().unwrap();
    assert!(
        before.contains(withdrawn),
        "withdrawn ask was pending {withdrawn:?}"
    );
    assert_two_sibling_consent_asks(&f, &a, &b);
}

/// Holds the reply for b.txt after Cingulate creates its card, before AFT can
/// record the id. Other requests and answers continue through the normal fake.
#[cfg(unix)]
struct DelayedSiblingRequest {
    fake: Arc<FakeCingulate>,
    received: Arc<Notify>,
    release: Arc<Notify>,
}

#[cfg(unix)]
impl ConsentTransport for DelayedSiblingRequest {
    fn call(&self, call: ConsentCall) -> ConsentFuture {
        let delayed = call.method == "consent.request"
            && call.params["paths"][0]
                .as_str()
                .is_some_and(|path| path.ends_with("b.txt"));
        let reply = SharedFake(Arc::clone(&self.fake)).call(call);
        let received = Arc::clone(&self.received);
        let release = Arc::clone(&self.release);
        Box::pin(async move {
            let reply = reply.await?;
            if delayed {
                received.notify_one();
                release.notified().await;
            }
            Ok(reply)
        })
    }
}

#[cfg(unix)]
#[tokio::test]
async fn consent_folder_grant_withdraws_sibling_after_delayed_request_reply() {
    let _lock = CONSENT_TEST_LOCK.lock().await;
    let f = fixture(FakeCingulate::up());
    set_hold_budget_for_test(Some(Duration::from_secs(30)));
    let received = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    install_test_transport(Some(Arc::new(DelayedSiblingRequest {
        fake: Arc::clone(&f.fake),
        received: Arc::clone(&received),
        release: Arc::clone(&release),
    })));
    let sub = f.head_root.join("lateid");
    std::fs::create_dir_all(&sub).unwrap();
    let a = sub.join("a.txt");
    let b = sub.join("b.txt");
    std::fs::write(&a, "a contents\n").unwrap();
    std::fs::write(&b, "b contents\n").unwrap();
    let mut rx1 = f.send_read(&f.worker, &a, 903).await;
    // A read that finds a sibling without a receipt first sends that sibling's
    // request again. If b.txt came first, a.txt would wait for the held reply
    // and never file its own card.
    wait_for(|| f.asks().iter().any(|ask| ask.elicitation_id.is_some())).await;
    let mut rx2 = f.send_read(&f.worker, &b, 904).await;
    tokio::time::timeout(Duration::from_secs(30), received.notified())
        .await
        .expect("sibling card exists while its request reply is held");
    // Recovery can resend a request under its original key before the first
    // receipt is recorded, so wait for two distinct keys and count user asks by
    // key.
    let requests_deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    loop {
        let keys: std::collections::HashSet<String> = f
            .fake
            .calls("consent.request")
            .iter()
            .filter_map(|request| request["call_key"].as_str().map(str::to_owned))
            .collect();
        if keys.len() >= 2 || tokio::time::Instant::now() >= requests_deadline {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let requests = assert_two_sibling_consent_asks(&f, &a, &b);
    let key1 = call_key_for_file(&requests, "a.txt");
    let key2 = call_key_for_file(&requests, "b.txt");
    let records = f.asks();
    let sibling = records
        .iter()
        .find(|record| record.call_key.as_deref() == Some(&key2))
        .expect("sibling ask is persisted before its request");
    assert_eq!(sibling.elicitation_id, None, "{records:?}");
    f.fake.answer(
        &key1,
        json!({"state": "settled", "outcome": "allow_scope", "answered_by": "user"}),
    );
    let r1 = tokio::time::timeout(Duration::from_secs(30), rx1.recv())
        .await
        .expect("covering call completes before releasing the sibling id")
        .expect("writer stays open");
    let v1: Value = serde_json::from_slice(&r1.body).unwrap();
    assert!(text(&v1).contains("a contents"), "{v1}");
    assert_eq!(f.worker_grants().len(), 1);
    assert_eq!(f.worker_grants()[0].kind, GrantKind::Subtree);
    assert!(f.fake.calls("consent.withdraw").is_empty());
    release.notify_one();
    let r2 = tokio::time::timeout(Duration::from_secs(30), rx2.recv())
        .await
        .expect("late sibling resumes without a second answer")
        .expect("writer stays open");
    let v2: Value = serde_json::from_slice(&r2.body).unwrap();
    assert!(text(&v2).contains("b contents"), "{v2}");
    let withdraws = f.fake.calls("consent.withdraw");
    assert_eq!(withdraws.len(), 1, "{withdraws:?}");
    let state = f.fake.state.lock().unwrap();
    let sibling_id = &state.asks[&key2];
    assert_eq!(withdraws[0]["elicitation_id"], json!(sibling_id));
    assert!(state.withdrawn.contains(sibling_id));
    assert!(!state.answers.contains_key(sibling_id));
}

/// The call key of the consent request for `file_name`. Parallel calls file
/// their requests in either order, so a test must not take the first one.
fn call_key_for_file(requests: &[Value], file_name: &str) -> String {
    requests
        .iter()
        .find(|request| {
            request["paths"][0]
                .as_str()
                .is_some_and(|path| path.ends_with(file_name))
        })
        .unwrap_or_else(|| panic!("no consent request for {file_name}: {requests:?}"))["call_key"]
        .as_str()
        .unwrap()
        .to_string()
}

#[cfg(unix)]
async fn wait_for_file_consent_requests(fake: &FakeCingulate, paths: &[&Path]) -> Vec<Value> {
    let mut requests = Vec::new();
    // Recovery can resend the same ask, so count neither attempts nor arrival
    // order: each requested file must have its own consent request on record.
    wait_for(|| {
        requests = fake.calls("consent.request");
        paths.iter().all(|path| {
            requests
                .iter()
                .any(|request| request["paths"] == json!([path]))
        })
    })
    .await;
    requests
}

#[cfg(unix)]
#[tokio::test]
async fn consent_folder_grant_leaves_uncovered_asks_pending() {
    let _lock = CONSENT_TEST_LOCK.lock().await;
    // Sibling folder: a grant for one directory never covers another.
    {
        let f = fixture(FakeCingulate::up());
        set_hold_budget_for_test(Some(Duration::from_millis(600)));
        let sub_a = f.head_root.join("sub_a");
        let sub_b = f.head_root.join("sub_b");
        std::fs::create_dir_all(&sub_a).unwrap();
        std::fs::create_dir_all(&sub_b).unwrap();
        let a = sub_a.join("a.txt");
        let b = sub_b.join("b.txt");
        std::fs::write(&a, "a contents\n").unwrap();
        std::fs::write(&b, "b contents\n").unwrap();
        let rx1 = f.send_read(&f.worker, &a, 911).await;
        let rx2 = f.send_read(&f.worker, &b, 912).await;
        let requests = wait_for_file_consent_requests(&f.fake, &[&a, &b]).await;
        let key1 = call_key_for_file(&requests, "a.txt");
        f.fake.answer(
            &key1,
            json!({"state": "settled", "outcome": "allow_scope", "answered_by": "user"}),
        );
        let v1 = receive_tool_reply(rx1).await;
        let v2 = receive_tool_reply(rx2).await;
        let v1 = f.retry_answered_read(&f.worker, &a, v1, 1000).await;
        assert!(text(&v1).contains("a contents"), "{v1}");
        assert_eq!(code(&v2), "access_pending", "sibling stays pending {v2}");
        assert!(
            f.fake.calls("consent.withdraw").is_empty(),
            "no withdraw for sibling"
        );
    }
    // Different operation: a read folder grant never covers a write ask.
    {
        let f = fixture(FakeCingulate::up());
        set_hold_budget_for_test(Some(Duration::from_millis(600)));
        let sub = f.head_root.join("opdir");
        std::fs::create_dir_all(&sub).unwrap();
        let a = sub.join("a.txt");
        let b = sub.join("b.txt");
        std::fs::write(&a, "a contents\n").unwrap();
        std::fs::write(&b, "old\n").unwrap();
        let rx1 = f.send_read(&f.worker, &a, 913).await;
        let rx2 = f
            .send_tool(
                &f.worker,
                "write",
                json!({"path": b, "content": "new\n"}),
                914,
                scope_dispatch,
            )
            .await;
        let requests = wait_for_file_consent_requests(&f.fake, &[&a, &b]).await;
        let read_key = call_key_for_file(&requests, "a.txt");
        f.fake.answer(
            &read_key,
            json!({"state": "settled", "outcome": "allow_scope", "answered_by": "user"}),
        );
        let v1 = receive_tool_reply(rx1).await;
        let v2 = receive_tool_reply(rx2).await;
        let v1 = f.retry_answered_read(&f.worker, &a, v1, 1000).await;
        assert!(text(&v1).contains("a contents"), "{v1}");
        assert_eq!(code(&v2), "access_pending", "write stays pending {v2}");
        assert!(
            f.fake.calls("consent.withdraw").is_empty(),
            "no withdraw for write"
        );
    }
    // Another epoch: same session and path shape, different scope epoch.
    {
        let f = fixture(FakeCingulate::up());
        set_hold_budget_for_test(Some(Duration::from_millis(600)));
        let sub = f.head_root.join("epochdir");
        std::fs::create_dir_all(&sub).unwrap();
        let a = sub.join("a.txt");
        let b = sub.join("b.txt");
        std::fs::write(&a, "a contents\n").unwrap();
        std::fs::write(&b, "b contents\n").unwrap();
        let epoch8: subc_protocol::scope::ScopeStamp = serde_json::from_value(json!({
            "owner": {"kind": "reserved", "module_id": "prefrontal"},
            "ref": "worker",
            "scope_epoch": 8,
            "kind": "worker",
            "parent": {"owner": {"kind": "reserved", "module_id": "prefrontal"}, "ref": "head", "scope_epoch": 7},
            "owner_authorized": true,
        }))
        .unwrap();
        let other = identity(&f.worker.project_root, Some(epoch8));
        let rx1 = f.send_read(&f.worker, &a, 917).await;
        let rx2 = f.send_read(&other, &b, 918).await;
        let requests = wait_for_file_consent_requests(&f.fake, &[&a, &b]).await;
        let key1 = call_key_for_file(&requests, "a.txt");
        f.fake.answer(
            &key1,
            json!({"state": "settled", "outcome": "allow_scope", "answered_by": "user"}),
        );
        let v1 = receive_tool_reply(rx1).await;
        let v2 = receive_tool_reply(rx2).await;
        let v1 = f.retry_answered_read(&f.worker, &a, v1, 1000).await;
        assert!(text(&v1).contains("a contents"), "{v1}");
        assert_eq!(
            code(&v2),
            "access_pending",
            "other epoch stays pending {v2}"
        );
        assert!(
            f.fake.calls("consent.withdraw").is_empty(),
            "no withdraw across epochs"
        );
    }
}

#[cfg(unix)]
#[tokio::test]
async fn consent_folder_grant_request_wait_ignores_replayed_sibling() {
    let _lock = CONSENT_TEST_LOCK.lock().await;
    let f = fixture(FakeCingulate::up());
    set_hold_budget_for_test(Some(Duration::from_secs(5)));
    let sub = f.head_root.join("replaydir");
    std::fs::create_dir_all(&sub).unwrap();
    let a = sub.join("a.txt");
    let b = sub.join("b.txt");
    std::fs::write(&a, "a contents\n").unwrap();
    std::fs::write(&b, "b contents\n").unwrap();
    let mut rx1 = f.send_read(&f.worker, &a, 919).await;
    let requests = wait_for_file_consent_requests(&f.fake, &[&a]).await;
    let key1 = call_key_for_file(&requests, "a.txt");
    // Recovery can resend a persisted request before AFT saves the returned
    // elicitation id in the ask row. Replay it without relying on scheduler timing.
    let replay = f
        .fake
        .reply("consent.request", &requests[0])
        .unwrap()
        .unwrap();
    {
        let state = f.fake.state.lock().unwrap();
        assert_eq!(replay["elicitation_id"], json!(state.asks[&key1]));
        assert_eq!(state.asks.len(), 1, "a replay reuses the existing card");
    }
    assert_eq!(f.fake.calls("consent.request").len(), 2);
    let paths = [a.as_path(), b.as_path()];
    let waiting = wait_for_file_consent_requests(&f.fake, &paths);
    tokio::pin!(waiting);
    // Do not dispatch b.txt until the wait has observed both attempts for
    // a.txt. A request-count wait completes here, before b.txt can be filed.
    let polled = std::future::poll_fn(|cx| std::task::Poll::Ready(waiting.as_mut().poll(cx))).await;
    assert!(
        polled.is_pending(),
        "a replay must not satisfy the wait for b.txt"
    );
    let mut rx2 = f.send_read(&f.worker, &b, 920).await;
    let requests = waiting.await;
    let key2 = call_key_for_file(&requests, "b.txt");
    assert_two_sibling_consent_asks(&f, &a, &b);
    for key in [&key1, &key2] {
        f.fake
            .answer(key, json!({"state": "settled", "outcome": "deny"}));
    }
    for replies in [&mut rx1, &mut rx2] {
        let reply = tokio::time::timeout(Duration::from_secs(30), replies.recv())
            .await
            .unwrap()
            .unwrap();
        let reply: Value = serde_json::from_slice(&reply.body).unwrap();
        assert_eq!(code(&reply), "access_declined");
    }
}

#[cfg(unix)]
#[tokio::test]
async fn consent_deadline_during_settled_application_waits_for_the_real_answer() {
    let _lock = CONSENT_TEST_LOCK.lock().await;
    for after_claim in [false, true] {
        let f = fixture(FakeCingulate::up());
        set_hold_budget_for_test(Some(Duration::from_secs(1)));
        let gate = FinishGateOverride::install("subc-41-781", after_claim);
        let target = f.head_root.join("shared.txt");
        let mut first = f.send_read(&f.worker, &target, 781).await;
        wait_for(|| !f.fake.calls("consent.request").is_empty()).await;
        let request = &f.fake.calls("consent.request")[0];
        let original = request["call_key"].as_str().unwrap().to_owned();
        f.fake.answer(
            &original,
            json!({"state":"settled", "outcome":"allow_once", "answered_by":"user"}),
        );
        wait_for(|| gate.0.entered.load(Ordering::SeqCst)).await;

        SETTLED_DEADLINE_WAITING.store(false, Ordering::SeqCst);
        wait_for(|| SETTLED_DEADLINE_WAITING.load(Ordering::SeqCst) || !first.is_empty()).await;
        assert!(
            first.try_recv().is_err(),
            "a received answer must not promise another resume"
        );
        gate.release();
        let frame = tokio::time::timeout(Duration::from_secs(5), first.recv())
            .await
            .unwrap()
            .unwrap();
        let allowed: Value = serde_json::from_slice(&frame.body).unwrap();
        assert!(
            text(&allowed).contains("head-owned contents"),
            "the received answer must finish the original call: {allowed}"
        );
        assert_eq!(
            f.fake.state.lock().unwrap().asks.len(),
            1,
            "retry must reuse the original ask"
        );
        assert!(f
            .fake
            .calls("consent.request")
            .iter()
            .all(|request| request["call_key"] == original));
        assert!(f.asks().is_empty());
        assert!(f.worker_grants().is_empty());

        let mut second = f.send_read(&f.worker, &target, 783).await;
        wait_for(|| f.fake.state.lock().unwrap().asks.len() == 2).await;
        assert!(
            second.try_recv().is_err(),
            "allow_once cannot run another retry"
        );
        let requests = f.fake.calls("consent.request");
        let new_key = requests.last().unwrap()["call_key"].as_str().unwrap();
        assert_ne!(new_key, original);
        f.fake
            .answer(new_key, json!({"state":"settled", "outcome":"deny"}));
        // Bounds only the reply after a deny; a loaded runner once took over
        // 3 s, and a call that never replies still fails here.
        let frame = tokio::time::timeout(Duration::from_secs(30), second.recv())
            .await
            .unwrap()
            .unwrap();
        let refused: Value = serde_json::from_slice(&frame.body).unwrap();
        assert_eq!(code(&refused), "access_declined", "{refused}");
    }
}

#[cfg(unix)]
#[tokio::test]
async fn consent_retry_during_settled_claim_reuses_the_terminal_result() {
    static APPROVED_RUNS: AtomicU64 = AtomicU64::new(0);
    fn counted_read(request: RawRequest, ctx: &AppContext) -> Response {
        let response = read_dispatch(request, ctx);
        if response.success {
            APPROVED_RUNS.fetch_add(1, Ordering::SeqCst);
        }
        response
    }
    let _lock = CONSENT_TEST_LOCK.lock().await;
    let f = fixture(FakeCingulate::up());
    set_hold_budget_for_test(Some(Duration::from_secs(1)));
    let gate = FinishGateOverride::install("subc-41-791", true);
    let target = f.head_root.join("shared.txt");
    APPROVED_RUNS.store(0, Ordering::SeqCst);
    let mut first = f.send_with(&f.worker, &target, 791, counted_read).await;
    wait_for(|| !f.fake.calls("consent.request").is_empty()).await;
    let request = &f.fake.calls("consent.request")[0];
    f.fake.answer(
        request["call_key"].as_str().unwrap(),
        json!({"state":"settled", "outcome":"allow_once", "answered_by":"user"}),
    );
    wait_for(|| gate.0.entered.load(Ordering::SeqCst)).await;
    assert!(f.asks()[0].holder_is_live());
    SETTLED_WAITER_JOINED.store(false, Ordering::SeqCst);
    let mut retry = f.send_with(&f.worker, &target, 792, counted_read).await;
    wait_for(|| SETTLED_WAITER_JOINED.load(Ordering::SeqCst) || !retry.is_empty()).await;
    assert!(
        retry.try_recv().is_err(),
        "a settled holder must not return access_pending"
    );
    gate.release();
    let first = tokio::time::timeout(Duration::from_secs(30), first.recv())
        .await
        .unwrap()
        .unwrap();
    let retry = tokio::time::timeout(Duration::from_secs(30), retry.recv())
        .await
        .unwrap()
        .unwrap();
    let first: Value = serde_json::from_slice(&first.body).unwrap();
    let retry: Value = serde_json::from_slice(&retry.body).unwrap();
    assert!(text(&first).contains("head-owned contents"), "{first}");
    assert_eq!(text(&retry), text(&first));
    assert_eq!(f.fake.calls("consent.request").len(), 1);
    assert!(f.asks().is_empty());
    assert!(f.worker_grants().is_empty());
    assert_eq!(
        APPROVED_RUNS.load(Ordering::SeqCst),
        1,
        "share the result, not the one-time authority"
    );
    assert_eq!(
        code(&f.read(&f.worker, &target, 793).await),
        "access_pending"
    );
}

#[cfg(unix)]
struct DelayedSecondConsentReceipt {
    fake: Arc<FakeCingulate>,
    awaits: AtomicU64,
    second_waiting: Arc<Notify>,
    second_received: Arc<Notify>,
    release_second: Arc<Notify>,
}

#[cfg(unix)]
impl ConsentTransport for DelayedSecondConsentReceipt {
    fn call(&self, call: ConsentCall) -> ConsentFuture {
        SharedFake(Arc::clone(&self.fake)).call(call)
    }

    fn call_with_receipt(&self, call: ConsentCall, receipt: ConsentReceipt) -> ConsentFuture {
        let second =
            call.method == "consent.await" && self.awaits.fetch_add(1, Ordering::SeqCst) == 1;
        let reply = self.call(call);
        let waiting = Arc::clone(&self.second_waiting);
        let received = Arc::clone(&self.second_received);
        let release = Arc::clone(&self.release_second);
        Box::pin(async move {
            if second {
                waiting.notify_one();
            }
            let record = reply.await?;
            if second {
                received.notify_one();
                release.notified().await;
            }
            receipt(record).await
        })
    }
}

#[cfg(unix)]
async fn complete_overlap_with_delayed_receipt() -> (Fixture, PathBuf) {
    let f = fixture(FakeCingulate::up());
    set_hold_budget_for_test(None);
    let waiting = Arc::new(Notify::new());
    let received = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let transport = Arc::new(DelayedSecondConsentReceipt {
        fake: Arc::clone(&f.fake),
        awaits: AtomicU64::new(0),
        second_waiting: Arc::clone(&waiting),
        second_received: Arc::clone(&received),
        release_second: Arc::clone(&release),
    });
    install_test_transport(Some(transport.clone()));
    let target = f.head_root.join("shared.txt");
    let mut first = f.send_read(&f.worker, &target, 821).await;
    wait_for(|| transport.awaits.load(Ordering::SeqCst) >= 1).await;
    let mut second = f.send_read(&f.worker, &target, 822).await;
    tokio::time::timeout(Duration::from_secs(30), waiting.notified())
        .await
        .unwrap();
    let request = &f.fake.calls("consent.request")[0];
    f.fake.answer(
        request["call_key"].as_str().unwrap(),
        json!({"state":"settled", "outcome":"allow_once", "answered_by":"user"}),
    );
    tokio::time::timeout(Duration::from_secs(30), received.notified())
        .await
        .unwrap();
    let first = tokio::time::timeout(Duration::from_secs(30), first.recv())
        .await
        .unwrap()
        .unwrap();
    let first: Value = serde_json::from_slice(&first.body).unwrap();
    assert!(text(&first).contains("head-owned contents"), "{first}");
    // Sending the terminal frame happens after run_with_consent returns and its
    // SettlementOwner drops. The second call's receipt callback is still paused.
    std::fs::write(&target, "contents changed after the approved read\n").unwrap();
    release.notify_one();
    let second = tokio::time::timeout(Duration::from_secs(30), second.recv())
        .await
        .unwrap()
        .unwrap();
    let second: Value = serde_json::from_slice(&second.body).unwrap();
    assert_eq!(
        text(&second),
        text(&first),
        "the delayed overlapping call must retain the original result: {second}"
    );
    assert_eq!(
        f.fake.state.lock().unwrap().asks.len(),
        1,
        "both calls must use one permission ask"
    );
    assert_eq!(
        f.fake.calls("consent.request").len(),
        2,
        "only the two original overlapping calls requested consent"
    );
    assert!(f.asks().is_empty());
    assert!(
        f.worker_grants().is_empty(),
        "sharing a result must not install a standing grant"
    );
    (f, target)
}

#[cfg(unix)]
#[tokio::test]
async fn consent_overlapping_retry_keeps_result_after_settlement_owner_drops() {
    let _lock = CONSENT_TEST_LOCK.lock().await;
    let _completed = complete_overlap_with_delayed_receipt().await;
}

#[cfg(unix)]
#[tokio::test]
async fn consent_completed_overlap_group_is_not_a_result_cache() {
    let _lock = CONSENT_TEST_LOCK.lock().await;
    let (f, target) = complete_overlap_with_delayed_receipt().await;
    set_hold_budget_for_test(Some(Duration::from_millis(100)));
    let later = f.read(&f.worker, &target, 823).await;
    assert_eq!(
        code(&later),
        "access_pending",
        "a later call needs a new approval: {later}"
    );
    assert_eq!(f.fake.state.lock().unwrap().asks.len(), 2);
    let requests = f.fake.calls("consent.request");
    assert_ne!(
        requests[0]["call_key"],
        requests.last().unwrap()["call_key"]
    );
}

#[test]
fn consent_settled_wait_retry_message_is_exact() {
    assert_eq!(ACCESS_RETRY_MESSAGE, "The permission answer has been received but is still being applied. Retry this same call now; do not wait for another resume.");
}

#[cfg(unix)]
#[tokio::test]
async fn consent_settled_application_bound_says_retry_now_and_preserves_once() {
    let _lock = CONSENT_TEST_LOCK.lock().await;
    let f = fixture(FakeCingulate::up());
    set_hold_budget_for_test(Some(Duration::from_secs(1)));
    SETTLED_WAIT_OVERRIDE_MS.store(50, Ordering::SeqCst);
    let gate = FinishGateOverride::install("subc-41-801", true);
    let target = f.head_root.join("shared.txt");
    let mut first = f.send_read(&f.worker, &target, 801).await;
    wait_for(|| !f.fake.calls("consent.request").is_empty()).await;
    let request = &f.fake.calls("consent.request")[0];
    f.fake.answer(
        request["call_key"].as_str().unwrap(),
        json!({"state":"settled", "outcome":"allow_once", "answered_by":"user"}),
    );
    wait_for(|| gate.0.entered.load(Ordering::SeqCst)).await;
    let retry = f.read(&f.worker, &target, 802).await;
    assert_eq!(code(&retry), "access_retry", "{retry}");
    assert!(text(&retry).contains(ACCESS_RETRY_MESSAGE), "{retry}");
    let frame = tokio::time::timeout(Duration::from_secs(5), first.recv())
        .await
        .unwrap()
        .unwrap();
    let expired: Value = serde_json::from_slice(&frame.body).unwrap();
    assert_eq!(code(&expired), "access_retry", "{expired}");
    assert!(text(&expired).contains(ACCESS_RETRY_MESSAGE), "{expired}");
    let cleanup_pending = f.read(&f.worker, &target, 804).await;
    assert_eq!(code(&cleanup_pending), "access_retry", "{cleanup_pending}");
    assert!(text(&cleanup_pending).contains(ACCESS_RETRY_MESSAGE));
    gate.release();
    wait_for(|| gate.0.completed.load(Ordering::SeqCst)).await;
    wait_for(|| f.asks().iter().all(|ask| !ask.holder_is_live())).await;
    let allowed = f.settled_read(&f.worker, &target, 803).await;
    assert!(text(&allowed).contains("head-owned contents"), "{allowed}");
    assert_eq!(f.fake.state.lock().unwrap().asks.len(), 1);
    assert!(f.asks().is_empty());
}

#[cfg(unix)]
#[tokio::test]
async fn consent_deadline_during_settled_denial_returns_the_refusal() {
    let _lock = CONSENT_TEST_LOCK.lock().await;
    let f = fixture(FakeCingulate::up());
    set_hold_budget_for_test(Some(Duration::from_secs(1)));
    let gate = FinishGateOverride::install("subc-41-811", false);
    let target = f.head_root.join("shared.txt");
    let mut first = f.send_read(&f.worker, &target, 811).await;
    wait_for(|| !f.fake.calls("consent.request").is_empty()).await;
    let request = &f.fake.calls("consent.request")[0];
    SETTLED_DEADLINE_WAITING.store(false, Ordering::SeqCst);
    f.fake.answer(
        request["call_key"].as_str().unwrap(),
        json!({"state":"settled", "outcome":"deny"}),
    );
    wait_for(|| gate.0.entered.load(Ordering::SeqCst)).await;
    wait_for(|| SETTLED_DEADLINE_WAITING.load(Ordering::SeqCst) || !first.is_empty()).await;
    assert!(
        first.try_recv().is_err(),
        "a received denial must not promise another resume"
    );
    gate.release();
    let frame = tokio::time::timeout(Duration::from_secs(5), first.recv())
        .await
        .unwrap()
        .unwrap();
    let refused: Value = serde_json::from_slice(&frame.body).unwrap();
    assert_eq!(code(&refused), "access_declined", "{refused}");
    assert!(f.asks().is_empty());
    assert!(f.worker_grants().is_empty());
}

#[cfg(unix)]
#[tokio::test]
async fn consent_cancelled_finish_releases_claim_for_identical_retry() {
    let _lock = CONSENT_TEST_LOCK.lock().await;
    for after_claim in [false, true] {
        cancel_finish_at(after_claim).await;
    }
}

#[cfg(unix)]
async fn cancel_finish_at(after_claim: bool) {
    let mut f = fixture(FakeCingulate::up());
    set_hold_budget_for_test(Some(Duration::from_secs(8)));
    let gate = FinishGateOverride::install("subc-41-761", after_claim);
    let target = f.head_root.join("shared.txt");
    let _first = f.send_read(&f.worker, &target, 761).await;
    wait_for(|| !f.fake.calls("consent.request").is_empty()).await;
    let request = &f.fake.calls("consent.request")[0];
    f.fake.answer(
        request["call_key"].as_str().unwrap(),
        json!({"state":"settled", "outcome":"allow_once", "answered_by":"user"}),
    );
    wait_for(|| gate.0.entered.load(Ordering::SeqCst)).await;
    assert_eq!(f.asks()[0].holder_is_live(), after_claim);

    // Losing the caller drops the receipt future while its blocking database
    // work is still completing. No tool rerun can take ownership of this claim.
    f.connection_cancel.cancel();
    wait_for(|| HELD.lock().unwrap().get(&route_key(41, 1)).is_none()).await;
    gate.release();
    assert_claim_cleared_then_retry(&mut f, &target, 762).await;
}

#[cfg(unix)]
async fn assert_claim_cleared_then_retry(f: &mut Fixture, target: &Path, corr: u64) {
    let cleared = tokio::time::timeout(Duration::from_secs(30), async {
        while !f.asks().is_empty() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await;
    assert!(
        cleared.is_ok(),
        "cancelled finish left a live holder: {:?}",
        f.asks()
    );

    f.connection_cancel = PersistentCancelSignal::new();
    install_test_transport(Some(Arc::new(SharedFake(Arc::clone(&f.fake)))));
    let mut retry = f.send_read(&f.worker, target, corr).await;
    wait_for(|| f.fake.calls("consent.request").len() == 2).await;
    let request = &f.fake.calls("consent.request")[1];
    f.fake.answer(
        request["call_key"].as_str().unwrap(),
        json!({"state":"settled", "outcome":"allow_once", "answered_by":"user"}),
    );
    let frame = tokio::time::timeout(Duration::from_secs(30), retry.recv())
        .await
        .unwrap()
        .unwrap();
    let reply: Value = serde_json::from_slice(&frame.body).unwrap();
    assert!(text(&reply).contains("head-owned contents"), "{reply}");
    assert!(f.asks().is_empty());
    assert!(f.worker_grants().is_empty());
}

/// Models route cleanup after a consent reply has arrived but before the
/// transport returns it to the held tool call.
struct ReceiptGate {
    fake: Arc<FakeCingulate>,
    received: Arc<Notify>,
    release: Arc<Notify>,
}

impl ConsentTransport for ReceiptGate {
    fn supports_folder_choice(
        &self,
        timeout: Duration,
    ) -> aft_subc::testing::consent::presence::CapabilityFuture {
        SharedFake(Arc::clone(&self.fake)).supports_folder_choice(timeout)
    }

    fn call(&self, call: ConsentCall) -> ConsentFuture {
        self.call_with_receipt(call, Box::new(|record| Box::pin(async { Ok(record) })))
    }

    fn call_with_receipt(&self, call: ConsentCall, receipt: ConsentReceipt) -> ConsentFuture {
        let reply = SharedFake(Arc::clone(&self.fake)).call(call.clone());
        let received = Arc::clone(&self.received);
        let release = Arc::clone(&self.release);
        Box::pin(async move {
            let result = receipt(reply.await?).await?;
            if call.method == "consent.await"
                && matches!(decode_record(&result), Ok(settled) if settled != Settlement::Pending)
            {
                received.notify_one();
                release.notified().await;
            }
            Ok(result)
        })
    }
}

#[cfg(unix)]
#[tokio::test]
async fn consent_cancelled_receipt_releases_claim_before_handoff() {
    let _lock = CONSENT_TEST_LOCK.lock().await;
    let mut f = fixture(FakeCingulate::up());
    set_hold_budget_for_test(Some(Duration::from_secs(8)));
    let received = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    install_test_transport(Some(Arc::new(ReceiptGate {
        fake: Arc::clone(&f.fake),
        received: Arc::clone(&received),
        release: Arc::clone(&release),
    })));
    let target = f.head_root.join("shared.txt");
    let _first = f.send_read(&f.worker, &target, 771).await;
    wait_for(|| !f.fake.calls("consent.request").is_empty()).await;
    let request = &f.fake.calls("consent.request")[0];
    f.fake.answer(
        request["call_key"].as_str().unwrap(),
        json!({"state":"settled", "outcome":"allow_once", "answered_by":"user"}),
    );
    tokio::time::timeout(Duration::from_secs(30), received.notified())
        .await
        .unwrap();
    assert!(f.asks()[0].holder_is_live());
    f.connection_cancel.cancel();
    wait_for(|| HELD.lock().unwrap().get(&route_key(41, 1)).is_none()).await;
    release.notify_one();
    assert_claim_cleared_then_retry(&mut f, &target, 772).await;
}

include!("scope_cases.rs");
include!("relay_and_platform_cases.rs");
