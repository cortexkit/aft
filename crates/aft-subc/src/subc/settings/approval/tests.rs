use super::stand_in::{owner_required, ClientSide, Core, Question};
use super::*;
use crate::access_policy::AskRoute;

/// The service's side of one connection.
struct Service {
    app: Arc<App>,
    asked: mpsc::UnboundedReceiver<Question>,
    /// Ends when nothing on AFT's side keeps the connection any more.
    own: tokio::task::JoinHandle<()>,
    replies: readiness::PendingControlReplies,
    client: ClientSide,
    watch: Option<ApprovalWatch>,
}

const BOTH: [Core; 2] = [Core::Older, Core::Since25_47];

impl Service {
    fn connect(core: Core) -> (Self, Arc<readiness::DaemonControl>) {
        let (writer, mut written) = mpsc::channel::<WriterFrame>(16);
        let replies = readiness::PendingControlReplies::default();
        let control = Arc::new(readiness::DaemonControl::new(
            writer,
            Arc::new(DispatchPathMetrics::new()),
            PROTOCOL_VERSION,
            vec![],
            vec![],
            replies.clone(),
            2,
        ));
        let (questions, asked) = mpsc::unbounded_channel();
        let client = ClientSide::start(questions.clone());
        control.approval_line.allow_client(&client.connection_file);
        let answers = replies.clone();
        let own = tokio::spawn(async move {
            while let Some(frame) = written.recv().await {
                if frame.header.ty != FrameType::Request {
                    continue;
                }
                let question = Question::own(&frame, answers.clone());
                match core {
                    Core::Older => {
                        question.answer(FrameType::Error, owner_required());
                    }
                    Core::Since25_47 => {
                        let _ = questions.send(question);
                    }
                }
            }
        });
        let service = Self {
            app: crate::subc::test_support::test_ctx().app(),
            asked,
            own,
            replies,
            client,
            watch: None,
        };
        (service, control)
    }

    fn start(core: Core, greeting: (bool, bool)) -> Self {
        let (mut service, control) = Self::connect(core);
        // The task that follows the state keeps the connection's side alive.
        service.watch = Some(ApprovalWatch::start(greeting, &service.app, &control, None));
        service
    }

    async fn request(&mut self) -> Question {
        tokio::time::timeout(Duration::from_secs(30), self.asked.recv())
            .await
            .expect("AFT sends a request")
            .unwrap()
    }

    async fn opened(&mut self) -> Question {
        let question = self.request().await;
        assert_eq!(
            question.body,
            json!({"op": "config.watch", "modules": ["aft"]})
        );
        question
    }

    async fn announce(&mut self, watch: &Question, on: bool) {
        let state = json!({"op": "config.watch", "event": "resync", "modules": [], "stamped": on});
        assert!(watch.answer(FrameType::StreamData, state));
        self.wait_for(on).await;
        let status = self.request().await;
        assert_eq!(status.body, json!({"op":"config.status"}));
        let mut reply = subc_control::config::ConfigStatus::default();
        reply.state = if on { "active" } else { "unstamped" }.into();
        reply.approval = on.then(|| subc_control::config::ConfigApproval::new(true, None));
        assert!(status.answer(
            FrameType::Response,
            json!({"op":"config.status", "status":reply})
        ));
        let approval = self.app.settings_approval().unwrap();
        tokio::time::timeout(Duration::from_secs(5), async {
            while approval.project_settings_protected() != Some(on) {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("status arrives for this resync");
    }

    async fn wait_for(&self, on: bool) {
        let approval = self.app.settings_approval().unwrap();
        tokio::time::timeout(Duration::from_secs(30), async {
            while approval.announced_on() != on {
                tokio::time::sleep(Duration::from_millis(2)).await;
            }
        })
        .await
        .expect("the announced state arrives");
    }

    /// The next question about the files that the service holds back.
    async fn question(&mut self) -> Question {
        let question = self.request().await;
        assert_eq!(question.body, json!({"op": "config.modules"}));
        question
    }

    /// Ask as a file tool does, from a thread outside the runtime.
    fn ask(&self, file: &'static str) -> tokio::task::JoinHandle<bool> {
        let approval = self.app.settings_approval().unwrap();
        tokio::task::spawn_blocking(move || approval.holds_back(file))
    }

    /// Status always uses the same client connection, including when watch
    /// and file questions can be served on the module's own connection.
    fn assert_connections(&self) {
        assert_eq!(self.client.opened(), 1);
    }
}

#[tokio::test]
async fn settings_approval_follows_the_announced_state_and_asks_before_a_write() {
    for core in BOTH {
        follows_the_state_and_asks(core).await;
    }
}

async fn follows_the_state_and_asks(core: Core) {
    let mut service = Service::start(core, (true, true));
    let approval = service.app.settings_approval().unwrap();
    assert!(!approval.announced_on(), "nothing is known yet");
    let watch = service.opened().await;
    service.announce(&watch, true).await;
    // Nobody waits for the end of the watch when AFT drains its requests.
    assert_eq!(service.replies.len(), 0);

    let modules = |rows: Value| json!({"op": "config.modules", "stamped": true, "modules": rows});
    let rows = modules(json!([
        {"module_id": "daemon", "gated": true, "status": "adopted"},
        {"module_id": "sample", "gated": true, "status": "a later service's word", "new": 1},
        {"module_id": "reads-itself", "gated": false, "status": "ungated"},
        {"module_id": "in-a-project", "project_id": "p", "gated": true, "status": "adopted"},
    ]));
    let mut off = rows.clone();
    off["stamped"] = json!(false);
    let mut unsaid = rows.clone();
    unsaid.as_object_mut().unwrap().remove("stamped");
    let mut ungated = rows.clone();
    ungated["modules"][1]
        .as_object_mut()
        .unwrap()
        .remove("gated");
    let mut other_reply = rows.clone();
    other_reply["op"] = json!("config.status");
    for (file, reply, expected) in [
        ("sample.jsonc", &rows, true),
        ("reads-itself.jsonc", &rows, false),
        ("in-a-project.jsonc", &rows, false),
        ("no-module.jsonc", &rows, false),
        ("Sample.jsonc", &rows, false),
        ("sample", &rows, false),
        // The service's own files have no row, or none that has to say so.
        ("subc.jsonc", &rows, true),
        ("daemon.jsonc", &modules(json!([])), true),
        ("sample.jsonc", &modules(json!([])), false),
        ("sample.jsonc", &off, false),
        ("subc.jsonc", &off, false),
        ("sample.jsonc", &ungated, false),
        ("sample.jsonc", &unsaid, false),
        ("subc.jsonc", &unsaid, false),
        ("sample.jsonc", &other_reply, false),
    ] {
        let asked = service.ask(file);
        let question = service.question().await;
        assert!(question.answer(FrameType::Response, reply.clone()));
        assert_eq!(asked.await.unwrap(), expected, "{file}: {reply}");
    }

    // A service that doesn't know the question, or can't answer it now.
    for code in ["unknown_control_op", "config_busy"] {
        let asked = service.ask("subc.jsonc");
        let refusal = json!(ErrorBody::new(code, "refused"));
        assert!(service.question().await.answer(FrameType::Error, refusal));
        assert!(!asked.await.unwrap(), "{code}");
    }

    // An answer that comes too late is a "no", also for the next question.
    let started = Instant::now();
    let unanswered = service.ask("sample.jsonc");
    let late = service.question().await;
    assert!(!unanswered.await.unwrap());
    let waited = started.elapsed();
    assert!(waited >= Duration::from_millis(900), "{waited:?}");
    assert!(waited < Duration::from_secs(20), "{waited:?}");
    let asked = service.ask("sample.jsonc");
    let question = service.question().await;
    late.answer(FrameType::Response, rows.clone());
    question.answer(FrameType::Response, off);
    assert!(!asked.await.unwrap());

    service.announce(&watch, false).await;
    service.announce(&watch, true).await;
    service.assert_connections();
}

#[tokio::test]
async fn settings_approval_question_at_the_start_ends_in_time() {
    for core in BOTH {
        let (mut service, control) = Service::connect(core);
        let asking = control.clone();
        let started = Instant::now();
        let asked = tokio::spawn(async move { is_on(&asking).await });
        let _unanswered = service.question().await;
        assert_eq!(asked.await.unwrap(), None);
        let waited = started.elapsed();
        assert!(waited >= Duration::from_millis(1900), "{waited:?}");
        assert!(waited < Duration::from_secs(20), "{waited:?}");

        for on in [true, false] {
            let asking = control.clone();
            let asked = tokio::spawn(async move { is_on(&asking).await });
            let reply = json!({"op": "config.modules", "stamped": on, "modules": []});
            let question = service.question().await;
            assert!(question.answer(FrameType::Response, reply));
            assert_eq!(asked.await.unwrap(), Some(on));
        }
        // The watch uses the connection that the questions opened.
        service.watch = Some(ApprovalWatch::start(
            (true, true),
            &service.app,
            &control,
            None,
        ));
        let watch = service.opened().await;
        service.announce(&watch, true).await;
        service.assert_connections();
    }
}

/// AFT has no identity to show on a client connection when the service didn't
/// start it, and a service can have no socket for clients.
#[tokio::test]
async fn settings_approval_stays_unknown_without_a_client_connection() {
    let (mut service, control) = Service::connect(Core::Older);
    std::fs::remove_file(&service.client.connection_file).unwrap();
    assert_eq!(is_on(&control).await, None);
    assert_eq!(service.client.opened(), 0);
    assert!(service.asked.try_recv().is_err());
}

#[tokio::test]
async fn settings_file_that_stops_waiting_for_approval_is_not_written() {
    let dir = tempfile::tempdir().unwrap();
    let folder = dir.path().canonicalize().unwrap();
    let file = folder.join("sample.jsonc");
    std::fs::write(&file, "{}\n").unwrap();
    let mut service = Service::start(Core::Older, (true, true));
    let watch = service.opened().await;
    service.announce(&watch, true).await;
    let answer = |gated: bool| {
        json!({"op": "config.modules", "stamped": true, "modules": [
            {"module_id": "sample", "gated": gated, "status": "adopted"}
        ]})
    };

    for gated_at_the_write in [true, false] {
        let approval = service.app.settings_approval().unwrap();
        let (folder, target) = (folder.clone(), file.clone());
        let text = format!("{{\"gated\": {gated_at_the_write}}}\n");
        let call = tokio::task::spawn_blocking(move || {
            use settings_approval::{admit, Tool, ToolCall};
            let _call = ToolCall::enter(approval, folder, Tool::Write);
            let target = crate::path_identity::normalize_path(&target);
            assert!(admit(&target), "held back when the call is checked");
            crate::edit::atomic_write_source(&target, text.as_bytes()).is_ok()
        });
        let question = service.question().await;
        assert!(question.answer(FrameType::Response, answer(true)));
        let question = service.question().await;
        assert!(question.answer(FrameType::Response, answer(gated_at_the_write)));
        assert_eq!(call.await.unwrap(), gated_at_the_write);
        // The refused write leaves the text of the first one.
        assert_eq!(
            std::fs::read_to_string(&file).unwrap(),
            "{\"gated\": true}\n"
        );
    }
}

#[tokio::test]
async fn settings_approval_state_is_forgotten_when_the_watch_or_the_connection_ends() {
    for core in BOTH {
        let mut service = Service::start(core, (true, true));
        let watch = service.opened().await;
        service.announce(&watch, true).await;
        let ended = json!(ErrorBody::new("config_unavailable", "gone"));
        assert!(watch.answer(FrameType::Error, ended));
        service.wait_for(false).await;
        // AFT opens the watch again and learns the state from its first event.
        let again = service.opened().await;
        service.announce(&again, true).await;
        service.assert_connections();

        let approval = service.app.settings_approval().unwrap();
        service.watch.take();
        assert!(service.app.settings_approval().is_none());
        service.client.all_closed().await;
        // A call that still runs gets no answer once the connection is gone.
        (&mut service.own).await.unwrap();
        let late = tokio::task::spawn_blocking(move || approval.holds_back("sample.jsonc"));
        assert!(!late.await.unwrap());
        service.assert_connections();
    }
}

#[tokio::test]
async fn settings_approval_is_unknown_with_an_older_service() {
    for greeting in [(false, false), (false, true), (true, false)] {
        let mut service = Service::start(Core::Older, greeting);
        assert!(service.app.settings_approval().is_none(), "{greeting:?}");
        (&mut service.own).await.unwrap();
        assert!(service.asked.try_recv().is_err(), "{greeting:?}");
        assert_eq!(service.client.opened(), 0, "{greeting:?}");
    }
}

#[test]
fn settings_files_need_no_card_only_in_calls_that_could_show_one() {
    use super::super::super::call_policy::settings_without_card;
    let ctx = crate::subc::test_support::test_ctx();
    let consent = AskRoute::Consent {
        once: Vec::new(),
        launch: None,
    };
    let may = |route: &AskRoute, trust, tool: &str, arguments: Value| {
        settings_without_card(&ctx, route, trust, tool, &arguments).is_some()
    };
    let trusted = BindTrust::FirstParty;
    assert!(!may(&consent, trusted, "edit", json!({})), "no service");
    ctx.app()
        .set_settings_approval(Some(settings_approval::FixedApproval::new(true, true)));
    for tool in ["edit", "write", "apply_patch", "ast_replace"] {
        assert!(may(&consent, trusted, tool, json!({})), "{tool}");
        assert!(!may(&consent, BindTrust::Untrusted, tool, json!({})));
        for route in [
            AskRoute::Lowered,
            AskRoute::Deny,
            AskRoute::Unavailable,
            AskRoute::Elicitation { once: Vec::new() },
            AskRoute::Fork { tool: tool.into() },
        ] {
            assert!(!may(&route, trusted, tool, json!({})), "{tool}: {route:?}");
        }
        // A call from another computer.
        crate::context::confinement::with_remote_mutation(true, || {
            assert!(!may(&consent, trusted, tool, json!({})), "{tool}");
        });
    }
    assert!(may(&consent, trusted, "safety", json!({"op": "undo"})));
    for (tool, arguments) in [
        ("safety", json!({"op": "restore"})),
        ("bash", json!({})),
        ("read", json!({})),
        ("delete", json!({})),
        ("move", json!({})),
    ] {
        assert!(!may(&consent, trusted, tool, arguments), "{tool}");
    }
}
