use super::*;
use crate::access_policy::AskRoute;

/// The service's side of one connection.
struct Service {
    app: Arc<App>,
    written: mpsc::Receiver<WriterFrame>,
    replies: readiness::PendingControlReplies,
    watch: Option<ApprovalWatch>,
}

fn frame(kind: FrameType, corr: u64, body: Value) -> Frame {
    let body = serde_json::to_vec(&body).unwrap();
    Frame::build(kind, control_flags(), 0, 0, corr, body).unwrap()
}

impl Service {
    fn start(greeting: (bool, bool)) -> Self {
        let (writer, written) = mpsc::channel(16);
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
        let app = crate::subc::test_support::test_ctx().app();
        let watch = ApprovalWatch::start(greeting, &app, &control);
        // The task that follows the state keeps the connection's side alive.
        Self {
            app,
            written,
            replies,
            watch: Some(watch),
        }
    }

    async fn request(&mut self) -> (u64, Value, FrameType) {
        let frame = tokio::time::timeout(Duration::from_secs(30), self.written.recv())
            .await
            .expect("AFT sends a request")
            .unwrap();
        let body = serde_json::from_slice(&frame.body).unwrap_or(Value::Null);
        (frame.header.corr, body, frame.header.ty)
    }

    async fn opened(&mut self) -> u64 {
        let (corr, body, _) = self.request().await;
        assert_eq!(body, json!({"op": "config.watch", "modules": ["aft"]}));
        corr
    }

    async fn announce(&self, corr: u64, on: bool) {
        let state = json!({"op": "config.watch", "event": "resync", "modules": [], "stamped": on});
        assert!(self
            .replies
            .resolve(frame(FrameType::StreamData, corr, state)));
        self.wait_for(on).await;
    }

    async fn wait_for(&self, on: bool) {
        let approval = self.app.settings_approval().unwrap();
        tokio::time::timeout(Duration::from_secs(30), async {
            while approval.announced_on() != on {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("the announced state arrives");
    }

    /// The next question about the files that the service holds back.
    async fn question(&mut self) -> u64 {
        let (corr, body, _) = self.request().await;
        assert_eq!(body, json!({"op": "config.modules"}));
        corr
    }

    fn answer(&self, question: u64, reply: Value) {
        assert!(self
            .replies
            .resolve(frame(FrameType::Response, question, reply)));
    }

    /// Ask as a file tool does, from a thread outside the runtime.
    fn ask(&self, file: &'static str) -> tokio::task::JoinHandle<bool> {
        let approval = self.app.settings_approval().unwrap();
        tokio::task::spawn_blocking(move || approval.holds_back(file))
    }
}

#[tokio::test]
async fn settings_approval_follows_the_announced_state_and_asks_before_a_write() {
    let mut service = Service::start((true, true));
    let approval = service.app.settings_approval().unwrap();
    assert!(!approval.announced_on(), "nothing is known yet");
    let corr = service.opened().await;
    service.announce(corr, true).await;
    // Nobody waits for the end of the watch when AFT drains its requests.
    assert_eq!(service.replies.len(), 0);

    let modules = |rows: Value| json!({"op": "config.modules", "stamped": true, "modules": rows});
    let rows = modules(json!([
        {"module_id": "daemon", "gated": true, "status": "adopted"},
        {"module_id": "sample", "gated": true, "status": "a later service's word", "new": 1},
        {"module_id": "reads-itself", "gated": false, "status": "ungated"},
        {"module_id": "older", "status": "adopted"},
        {"module_id": "in-a-project", "project_id": "p", "gated": true, "status": "adopted"},
    ]));
    let mut off = rows.clone();
    off["stamped"] = json!(false);
    let mut unsaid = rows.clone();
    unsaid.as_object_mut().unwrap().remove("stamped");
    let mut other_reply = rows.clone();
    other_reply["op"] = json!("config.status");
    for (file, reply, expected) in [
        ("sample.jsonc", &rows, true),
        ("reads-itself.jsonc", &rows, false),
        ("older.jsonc", &rows, false),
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
        ("sample.jsonc", &unsaid, false),
        ("subc.jsonc", &unsaid, false),
        ("sample.jsonc", &other_reply, false),
    ] {
        let asked = service.ask(file);
        let question = service.question().await;
        service.answer(question, reply.clone());
        assert_eq!(asked.await.unwrap(), expected, "{file}: {reply}");
    }

    // A service that doesn't know the question, or can't answer it now.
    for code in ["unknown_control_op", "config_busy", "owner_required"] {
        let asked = service.ask("subc.jsonc");
        let question = service.question().await;
        let refusal = json!(ErrorBody::new(code, "refused"));
        assert!(service
            .replies
            .resolve(frame(FrameType::Error, question, refusal)));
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
    let _ = service
        .replies
        .resolve(frame(FrameType::Response, late, rows.clone()));
    service.answer(question, off);
    assert!(!asked.await.unwrap());

    service.announce(corr, false).await;
    service.announce(corr, true).await;
}

#[tokio::test]
async fn settings_file_that_stops_waiting_for_approval_is_not_written() {
    let dir = tempfile::tempdir().unwrap();
    let folder = dir.path().canonicalize().unwrap();
    let file = folder.join("sample.jsonc");
    std::fs::write(&file, "{}\n").unwrap();
    let mut service = Service::start((true, true));
    let corr = service.opened().await;
    service.announce(corr, true).await;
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
        service.answer(question, answer(true));
        let question = service.question().await;
        service.answer(question, answer(gated_at_the_write));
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
    let mut service = Service::start((true, true));
    let corr = service.opened().await;
    service.announce(corr, true).await;
    let ended = json!(ErrorBody::new("config_unavailable", "gone"));
    assert!(service
        .replies
        .resolve(frame(FrameType::Error, corr, ended)));
    service.wait_for(false).await;
    // AFT opens the watch again and learns the state from its first event.
    let again = service.opened().await;
    assert_ne!(again, corr);
    service.announce(again, true).await;

    let approval = service.app.settings_approval().unwrap();
    service.watch.take();
    assert!(service.app.settings_approval().is_none());
    // A call that still runs gets no answer once the connection is gone.
    while !service.written.is_closed() && service.written.recv().await.is_some() {}
    let late = tokio::task::spawn_blocking(move || approval.holds_back("sample.jsonc"));
    assert!(!late.await.unwrap());
}

#[tokio::test]
async fn settings_approval_is_unknown_with_an_older_service() {
    for greeting in [(false, false), (false, true), (true, false)] {
        let mut service = Service::start(greeting);
        assert!(service.app.settings_approval().is_none(), "{greeting:?}");
        assert!(service.written.recv().await.is_none(), "{greeting:?}");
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
