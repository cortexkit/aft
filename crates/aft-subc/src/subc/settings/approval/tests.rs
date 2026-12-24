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

    /// Ask as a file tool does, from a thread outside the runtime.
    fn ask(&self) -> tokio::task::JoinHandle<bool> {
        let approval = self.app.settings_approval().unwrap();
        tokio::task::spawn_blocking(move || approval.confirm_on())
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

    for (kind, reply, expected) in [
        (
            FrameType::Response,
            json!({"op": "config.program_check", "stamped": true, "modules": []}),
            true,
        ),
        (
            FrameType::Response,
            json!({"op": "config.program_check", "stamped": false, "modules": []}),
            false,
        ),
        (
            FrameType::Response,
            json!({"op": "config.program_check", "modules": []}),
            false,
        ),
        // What a service from before this question answers.
        (
            FrameType::Error,
            json!(ErrorBody::new("unknown_control_op", "unknown op")),
            false,
        ),
    ] {
        let asked = service.ask();
        let (corr, body, _) = service.request().await;
        assert_eq!(body, json!({"op": "config.program_check", "modules": []}));
        assert!(service.replies.resolve(frame(kind, corr, reply.clone())));
        assert_eq!(asked.await.unwrap(), expected, "{reply}");
    }

    let started = Instant::now();
    let unanswered = service.ask();
    service.request().await;
    assert!(!unanswered.await.unwrap());
    let waited = started.elapsed();
    assert!(waited >= Duration::from_millis(900), "{waited:?}");
    assert!(waited < Duration::from_secs(20), "{waited:?}");

    service.announce(corr, false).await;
    service.announce(corr, true).await;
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
    let late = tokio::task::spawn_blocking(move || approval.confirm_on());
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
