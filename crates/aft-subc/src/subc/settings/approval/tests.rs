use super::stand_in::Question;
use super::*;
use crate::access_policy::AskRoute;

/// The service's side of one connection.
struct Service {
    app: Arc<App>,
    asked: mpsc::UnboundedReceiver<Question>,
    /// Ends when nothing on AFT's side keeps the connection any more.
    own: tokio::task::JoinHandle<()>,
    replies: readiness::PendingControlReplies,
    watch: Option<ApprovalWatch>,
}

impl Service {
    fn connect() -> (Self, Arc<readiness::DaemonControl>) {
        let (writer, mut written) = mpsc::channel::<WriterFrame>(16);
        let replies = readiness::PendingControlReplies::default();
        let control = Arc::new(readiness::DaemonControl::new(
            writer,
            Arc::new(DispatchPathMetrics::new()),
            PROTOCOL_VERSION,
            vec![],
            replies.clone(),
            2,
        ));
        let (questions, asked) = mpsc::unbounded_channel();
        let answers = replies.clone();
        let own = tokio::spawn(async move {
            while let Some(frame) = written.recv().await {
                if frame.header.ty != FrameType::Request {
                    continue;
                }
                let _ = questions.send(Question::own(&frame, answers.clone()));
            }
        });
        let service = Self {
            app: crate::subc::test_support::test_ctx().app(),
            asked,
            own,
            replies,
            watch: None,
        };
        (service, control)
    }

    fn start() -> Self {
        let (mut service, control) = Self::connect();
        // The task that follows the state keeps the connection's side alive.
        service.watch = Some(ApprovalWatch::start(&service.app, &control, None));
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
}

#[tokio::test]
async fn settings_approval_follows_the_announced_state_and_asks_before_a_write() {
    let mut service = Service::start();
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

    let asked = service.ask("subc.jsonc");
    let refusal = json!(ErrorBody::new("config_busy", "refused"));
    assert!(service.question().await.answer(FrameType::Error, refusal));
    assert!(!asked.await.unwrap());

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
}

#[tokio::test]
async fn settings_approval_question_at_the_start_ends_in_time() {
    let (mut service, control) = Service::connect();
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
    service.watch = Some(ApprovalWatch::start(&service.app, &control, None));
    let watch = service.opened().await;
    service.announce(&watch, true).await;
}

#[tokio::test]
async fn settings_approval_stays_unknown_after_a_refusal_or_incomplete_reply() {
    let (mut service, control) = Service::connect();
    for (kind, body) in [
        (FrameType::Error, json!(ErrorBody::new("busy", "refused"))),
        (
            FrameType::Response,
            json!({"op":"config.modules","modules":[]}),
        ),
        (
            FrameType::Response,
            json!({"op":"config.modules","stamped":false}),
        ),
        (
            FrameType::Response,
            json!({"op":"config.modules","stamped":false,"modules":[{"module_id":"aft"}]}),
        ),
    ] {
        let asking = control.clone();
        let asked = tokio::spawn(async move { is_on(&asking).await });
        assert!(service.question().await.answer(kind, body));
        assert_eq!(asked.await.unwrap(), None);
    }
}

#[tokio::test]
async fn settings_approval_owner_refusal_without_local_identity_stays_unknown() {
    let (mut service, control) = Service::connect();
    let asking = control.clone();
    let asked = tokio::spawn(async move { is_on(&asking).await });
    assert!(service.question().await.answer(
        FrameType::Error,
        json!(ErrorBody::new("owner_required", "refused")),
    ));
    assert_eq!(asked.await.unwrap(), None);
    assert!(control.approval_line.own_refused());
    assert_eq!(is_on(&control).await, None);
}

#[tokio::test]
async fn settings_file_that_stops_waiting_for_approval_is_not_written() {
    let dir = tempfile::tempdir().unwrap();
    let folder = dir.path().canonicalize().unwrap();
    let file = folder.join("sample.jsonc");
    std::fs::write(&file, "{}\n").unwrap();
    let mut service = Service::start();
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
    let mut service = Service::start();
    let watch = service.opened().await;
    service.announce(&watch, true).await;
    let ended = json!(ErrorBody::new("config_unavailable", "gone"));
    assert!(watch.answer(FrameType::Error, ended));
    service.wait_for(false).await;
    // AFT opens the watch again and learns the state from its first event.
    let again = service.opened().await;
    service.announce(&again, true).await;

    let approval = service.app.settings_approval().unwrap();
    service.watch.take();
    assert!(service.app.settings_approval().is_none());
    // A call that still runs gets no answer once the connection is gone.
    (&mut service.own).await.unwrap();
    let late = tokio::task::spawn_blocking(move || approval.holds_back("sample.jsonc"));
    assert!(!late.await.unwrap());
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
