//! Which undo history keeps a local file that a `runon` job's returned copy
//! replaced. Launch and undo both go through the real route handler, because
//! the route decides which history a chat's undo reads.

use super::*;
use crate::backup::namespace::{AgentHistory, Namespace};
use crate::backup::with_request_harness;
use crate::harness::Harness;
use aft_engine::test_bridge::bash_remote::remote_wire::{self, Daemon, Script};

const SESSION: &str = "return-undo";
const AGENT: &str = "head-agent";
const EDIT: &str = "edited while the job ran";
const SAVED: &str = "dist/hello.txt: returned (5 bytes), replacing a newer local version; undo restores that version\n";

static CONNECTIONS: std::sync::LazyLock<std::sync::Mutex<HashMap<PathBuf, PathBuf>>> =
    std::sync::LazyLock::new(std::sync::Mutex::default);

fn dispatch(mut request: RawRequest, ctx: &AppContext) -> Response {
    match request.command.as_str() {
        "bash" => {
            let root = ctx.config().project_root.clone().unwrap();
            request.params["workdir"] = json!(root);
            let launch = crate::bash_background::RemoteLaunch {
                explicit_runon: false,
                requested_platform: None,
                requested_vcpus: None,
                requested_memory_mib: None,
                requested_network: false,
                configured_env_names: Vec::new(),
                return_paths: Vec::new(),
                approved_workdir_folders: Vec::new(),
                refresh_workdir_folders: None,
                connection_file: CONNECTIONS.lock().unwrap().get(&root).cloned(),
                harness: "broca".into(),
                session: "session".into(),
                params: crate::exec_remote::FrozenParams {
                    remote_exec: Some(crate::exec_remote::policy::RemoteExecPolicy {
                        enabled: true,
                        ..Default::default()
                    }),
                    ..Default::default()
                },
            };
            crate::bash_background::with_remote_policy(Some(launch), || {
                crate::commands::bash::handle(&request, ctx)
            })
        }
        "undo" => crate::commands::undo::handle_undo(&request, ctx),
        "write" => crate::commands::write::handle_write(&request, ctx),
        other => panic!("unexpected dispatch: {other}"),
    }
}

struct Project {
    daemon: Daemon,
    _dir: tempfile::TempDir,
    root: ProjectRootId,
    storage: PathBuf,
    ctx: Arc<AppContext>,
    executor: Arc<Executor>,
}

impl Project {
    async fn new() -> Self {
        let daemon = remote_wire::daemon_with_capabilities(
            Script::GatedReturnVector("failed-missing"),
            &["exec-remote/v1", "exec-remote-return/v2"],
            1,
        )
        .await;
        let (dir, _) = test_support::test_root("return-undo");
        let project = dir.path().join("project");
        let storage = dir.path().join("storage");
        std::fs::create_dir(&project).unwrap();
        std::fs::create_dir(&storage).unwrap();
        let root = ProjectRootId::from_path(&project).unwrap();
        assert!(crate::git_test_support::git_command()
            .args(["init", "--quiet"])
            .current_dir(root.as_path())
            .status()
            .unwrap()
            .success());
        CONNECTIONS
            .lock()
            .unwrap()
            .insert(root.as_path().into(), daemon.connection().clone());
        let ctx = test_support::test_ctx();
        ctx.update_config(|config| {
            config.project_root = Some(root.as_path().into());
            config.storage_dir = Some(storage.clone());
            config.remote_exec.enabled = true;
            config.sandbox.profile.head = crate::config::SandboxMode::Off;
            config.experimental_bash_background = true;
        });
        let db = Arc::new(crate::db::DbMutex::new(
            crate::db::open(&storage.join("aft.db")).unwrap(),
        ));
        ctx.set_db(db.clone());
        ctx.bash_background().set_db_pool(db.clone());
        {
            // The project was last configured by a harness none of the chats use.
            let mut backup = ctx.backup().lock();
            backup.set_storage_dir_for_harness(storage.clone(), Harness::Runner, 72);
            backup.set_db_pool(db);
        }
        let hello = root.as_path().join("dist/hello.txt");
        std::fs::create_dir(hello.parent().unwrap()).unwrap();
        std::fs::write(&hello, "as submitted").unwrap();
        let executor = Arc::new(Executor::new());
        executor.register_actor(root.clone(), ctx.clone());
        Self {
            daemon,
            _dir: dir,
            root,
            storage,
            ctx,
            executor,
        }
    }

    fn hello(&self) -> PathBuf {
        self.root.as_path().join("dist/hello.txt")
    }

    /// A chat's route; `scope` is the kind, agent and epoch of its stamp.
    fn chat(
        &self,
        harness: &str,
        session: &str,
        scope: Option<(&str, &str, u64)>,
    ) -> RouteIdentity {
        let mut identity = route_test_fixtures::route_identity_with_harness(
            &self.root,
            session,
            BindTrust::FirstParty,
            harness,
        );
        let data = Arc::get_mut(&mut identity.0).unwrap();
        if let AuthenticatedPrincipal::RouteBind { harness: bound, .. } = &mut data.spawn_principal
        {
            *bound = harness.into();
        }
        data.scope = scope.map(|(kind, agent, epoch)| {
            serde_json::from_value(json!({
                "owner":{"kind":"reserved", "module_id":"prefrontal"},
                "ref":format!("{kind}-{agent}"), "scope_epoch":epoch, "kind":kind,
                "owner_authorized":true, "attributes":{"agent_id":agent}
            }))
            .unwrap()
        });
        identity
    }

    async fn call(&self, chat: &RouteIdentity, name: &str, arguments: Value) -> Value {
        let mut body = json!({"name":name, "arguments":arguments});
        if let Some(stamp) = &chat.scope {
            body["preset"] = json!(stamp.kind);
        }
        let frame = Frame::build(
            FrameType::Request,
            control_flags(),
            41,
            1,
            1,
            serde_json::to_vec(&body).unwrap(),
        )
        .unwrap();
        let (writer, mut replies) = mpsc::channel(8);
        let (bash, mut bash_replies) = mpsc::channel(8);
        let (touch, _touch) = mpsc::channel(8);
        let (entries, _entries) = mpsc::unbounded_channel();
        handle_tool_call(
            &writer,
            &frame,
            None,
            // The frame loop reads a worker's saved confinement before a call.
            Some(remote_policy::CarriedConfinement::read(&self.ctx, chat)),
            PhaseTrace::new(Instant::now()),
            &HashMap::from([(route_key(41, 1), chat.clone())]),
            &HashMap::new(),
            &ReclaimedRoutes::default(),
            &mut HashMap::new(),
            &self.executor,
            &Arc::default(),
            &Arc::new(PendingDeferredSetups::default()),
            &Arc::new(Notify::new()),
            &PersistentCancelSignal::new(),
            &bash,
            &touch,
            &Arc::new(DispatchPathMetrics::new()),
            &mut HashMap::new(),
            &mut HashMap::new(),
            &mut 1,
            &mut HashMap::new(),
            &mut HashMap::new(),
            &mut HashMap::new(),
            &mut HashMap::new(),
            dispatch,
            &DeferredResponseSender {
                entries,
                wake: Default::default(),
            },
            false,
            1024 * 1024,
            &drain::ModuleDrainWindow::default(),
            None,
        )
        .await
        .unwrap();
        tokio::time::timeout(Duration::from_secs(30), async {
            tokio::select! {
                done = bash_replies.recv() => {
                    serde_json::to_value(done.unwrap().response_for_test()).unwrap()
                }
                reply = replies.recv() => {
                    serde_json::from_slice(&reply.unwrap().frame.body).unwrap()
                }
            }
        })
        .await
        .expect("the call must answer")
    }

    /// Start a background job that returns `dist/hello.txt`, then edit the file.
    async fn launch_and_edit(&self, chat: &RouteIdentity) -> String {
        let reply = self
            .call(
                chat,
                "bash",
                json!({"command":"make dist", "description":"Building", "runon":"linux", "background":true,
                       "timeout":600_000,
                       "return_paths":["dist/hello.txt", "dist/absent.txt"]}),
            )
            .await;
        let task = reply["task_id"]
            .as_str()
            .unwrap_or_else(|| panic!("no task: {reply}"))
            .to_owned();
        self.daemon.wait_for_requests("exec.run", 1).await;
        std::fs::write(self.hello(), EDIT).unwrap();
        task
    }

    /// Let the job return its files, and give back what the task reports.
    async fn finish(&self, chat: &RouteIdentity, task: &str) -> String {
        self.daemon.acceptance_gate().notify_one();
        let status = || {
            self.ctx
                .bash_background()
                .observed_status(task, &chat.session, 8192)
                .expect("the task")
        };
        let ended = tokio::time::timeout(Duration::from_secs(30), async {
            while !status().info.status.is_terminal() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await;
        assert!(ended.is_ok(), "the job must end: {:?}", status());
        status().output_preview
    }

    async fn undo(&self, chat: &RouteIdentity) {
        let reply = self.call(chat, "safety", json!({"op":"undo"})).await;
        assert_eq!(
            std::fs::read_to_string(self.hello()).unwrap(),
            EDIT,
            "undo must restore the replaced version: {reply}"
        );
    }

    async fn write(&self, chat: &RouteIdentity, name: &str) -> String {
        let path = self.root.as_path().join(name);
        self.call(chat, "write", json!({"path":path, "content":"text\n"}))
            .await
            .to_string()
    }

    /// Entries for the returned file in one agent's history.
    fn agent_entries(&self, agent: &str, native: &Namespace) -> usize {
        AgentHistory::for_alias(&self.storage, agent, false)
            .unwrap()
            .run(native, true, || self.entries(&native.session))
    }

    fn entries(&self, session: &str) -> usize {
        let store = self.ctx.backup().lock();
        store.history(session, &self.hello()).len()
    }
}

/// `bash` doesn't bind a chat to its agent's history, so nothing but the
/// task's own scope stamp says whose history this is.
#[tokio::test]
async fn a_head_that_only_used_runon_can_undo_a_returned_file() {
    let project = Project::new().await;
    let head = project.chat("pi", SESSION, Some(("head", AGENT, 1)));
    let task = project.launch_and_edit(&head).await;
    let report = project.finish(&head, &task).await;
    assert!(report.contains(SAVED), "{report}");
    assert_eq!(std::fs::read(project.hello()).unwrap(), b"hello");
    project.undo(&head).await;
}

#[tokio::test]
async fn a_returned_file_is_undoable_from_the_session_the_head_moved_to() {
    let project = Project::new().await;
    let before = project.chat("pi", SESSION, Some(("head", AGENT, 1)));
    let after = project.chat("opencode", "moved", Some(("head", AGENT, 2)));
    let task = {
        project.write(&before, "before.txt").await;
        project.launch_and_edit(&before).await
    };
    project.write(&after, "after.txt").await;
    let report = project.finish(&before, &task).await;
    assert!(report.contains(SAVED), "{report}");
    project.undo(&after).await;
    // The old session's job didn't make that session the writer again.
    let refused = project.write(&before, "late.txt").await;
    assert!(refused.contains("moved to another harness"), "{refused}");
    project.write(&after, "later.txt").await;
    assert!(project.root.as_path().join("later.txt").exists());
}

/// The worker has the head's native session ID, but its undo reads the native
/// history, not the history of the agent bound to that ID.
#[tokio::test]
async fn a_worker_sharing_the_heads_session_id_keeps_its_native_history() {
    let project = Project::new().await;
    let head = project.chat("pi", SESSION, Some(("head", AGENT, 1)));
    project.write(&head, "head.txt").await;
    let worker = project.chat("pi", SESSION, Some(("worker", "worker-agent", 1)));
    remote_policy::catalog(
        json!({"op":"tool.catalog", "preset":"worker", "params":{"remote_exec":{"enabled":true}}}),
        &worker,
        &project.ctx,
    )
    .unwrap();
    let task = project.launch_and_edit(&worker).await;
    let report = project.finish(&worker, &task).await;
    assert!(report.contains(SAVED), "{report}");
    let native = Namespace::native(&Harness::Pi, SESSION);
    assert_eq!(project.agent_entries(AGENT, &native), 0);
    assert_eq!(
        with_request_harness("pi", || project.entries(SESSION)),
        1,
        "the worker's own harness, not the one that configured the project"
    );
    project.undo(&worker).await;
}

/// Another agent took over the native session while the job ran. Neither agent
/// could undo the save from its own chat, so the local file stays.
#[tokio::test]
async fn an_adopted_session_keeps_the_local_file_instead_of_the_returned_one() {
    let project = Project::new().await;
    let head = project.chat("pi", SESSION, Some(("head", AGENT, 1)));
    project.write(&head, "head.txt").await;
    let task = project.launch_and_edit(&head).await;
    let adopter = project.chat("pi", SESSION, Some(("head", "adopter", 1)));
    project.write(&adopter, "adopter.txt").await;
    let report = project.finish(&head, &task).await;
    assert!(
        report.contains(
            "dist/hello.txt: not returned (could not write it here: a newer local version could \
             not be saved for undo: this session now belongs to another agent)"
        ),
        "{report}"
    );
    assert_eq!(std::fs::read_to_string(project.hello()).unwrap(), EDIT);
    let native = Namespace::native(&Harness::Pi, SESSION);
    for agent in [AGENT, "adopter"] {
        assert_eq!(project.agent_entries(agent, &native), 0, "{agent}");
    }
}
