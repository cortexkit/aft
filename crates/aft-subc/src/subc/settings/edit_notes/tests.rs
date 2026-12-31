use super::*;
use crate::subc::test_support::{route_identity, test_root};
use subc_protocol::scope::ScopeStamp;

/// The service's side of one connection.
struct Service {
    ctx: Arc<AppContext>,
    control: Arc<readiness::DaemonControl>,
    written: mpsc::Receiver<WriterFrame>,
    replies: readiness::PendingControlReplies,
    notes: Option<EditNotes>,
    identity: RouteIdentity,
    _dir: tempfile::TempDir,
}

impl Service {
    fn start() -> Self {
        let (writer, written) = mpsc::channel(16);
        let replies = readiness::PendingControlReplies::default();
        let control = Arc::new(readiness::DaemonControl::new(
            writer,
            Arc::new(DispatchPathMetrics::new()),
            PROTOCOL_VERSION,
            vec![],
            replies.clone(),
            2,
        ));
        let ctx = crate::subc::test_support::test_ctx();
        let (dir, root) = test_root("settings-notes");
        ctx.set_db(Arc::new(crate::db::DbMutex::new(
            crate::db::open(&dir.path().join("grants.db")).unwrap(),
        )));
        Self {
            notes: Some(EditNotes::start(&ctx.app(), &control)),
            control,
            identity: route_identity(&root, "settings-notes"),
            ctx,
            written,
            replies,
            _dir: dir,
        }
    }

    /// A route of a session that the service has given this scope.
    fn with_scope(&self, stamp: Value) -> RouteIdentity {
        let scope: ScopeStamp = serde_json::from_value(stamp).unwrap();
        let (_dir, root) = test_root("settings-notes-scope");
        let mut identity = route_identity(&root, "settings-notes");
        Arc::get_mut(&mut identity.0).unwrap().scope = Some(scope);
        crate::subc::access_grants::register(&identity, &self.ctx).unwrap();
        identity
    }

    /// Report a change by `identity` as the end of its tool call does.
    fn report(&self, identity: &RouteIdentity, note: Note) {
        CallerNotes {
            app: Arc::downgrade(&self.ctx.app()),
            caller: Caller::of(identity).unwrap(),
        }
        .report(note);
    }

    async fn request(&mut self) -> (u64, Value) {
        let frame = tokio::time::timeout(Duration::from_secs(30), self.written.recv())
            .await
            .expect("AFT sends a note")
            .unwrap();
        (
            frame.header.corr,
            serde_json::from_slice(&frame.body).unwrap(),
        )
    }

    fn answer(&self, corr: u64) {
        let body = serde_json::to_vec(&json!({"op": EDIT_NOTE, "recorded": true})).unwrap();
        let frame = Frame::build(FrameType::Response, control_flags(), 0, 0, corr, body).unwrap();
        assert!(self.replies.resolve(frame));
    }
}

const PROTECTION_LINE: &str = "Settings protection is on. If this change needs approval, it takes effect only after the person approves it. The card usually appears within about half a minute.";

impl Service {
    async fn watch_protection(&mut self) -> (super::super::approval::ApprovalWatch, u64) {
        let watch =
            super::super::approval::ApprovalWatch::start(&self.ctx.app(), &self.control, None);
        let (corr, body) = self.request().await;
        assert_eq!(body, json!({"op": "config.watch", "modules": ["aft"]}));
        (watch, corr)
    }

    async fn announce_protection(&mut self, corr: u64, on: bool) {
        let body = json!({"op": "config.watch", "event": "resync", "modules": [], "stamped": on});
        let frame = Frame::build(
            FrameType::StreamData,
            control_flags(),
            0,
            0,
            corr,
            serde_json::to_vec(&body).unwrap(),
        )
        .unwrap();
        assert!(self.replies.resolve(frame));
        let approval = self.ctx.app().settings_approval().unwrap();
        let (corr, request) = self.request().await;
        assert_eq!(request["op"], "config.status");
        let mut status = subc_control::config::ConfigStatus::default();
        status.state = if on { "active" } else { "unstamped" }.into();
        status.approval = on.then(|| subc_control::config::ConfigApproval::new(true, None));
        let body = serde_json::to_vec(&json!({"op":"config.status", "status":status})).unwrap();
        let reply = Frame::build(FrameType::Response, control_flags(), 0, 0, corr, body).unwrap();
        assert!(self.replies.resolve(reply));
        tokio::time::timeout(Duration::from_secs(30), async {
            while approval.project_settings_protected() != Some(on) {
                tokio::time::sleep(Duration::from_millis(2)).await;
            }
        })
        .await
        .unwrap();
    }

    fn write_result(&self, path: &Path, versions: &[&[u8]]) -> String {
        let root = self._dir.path();
        let _recording = record(&self.ctx, &self.identity, BindTrust::FirstParty);
        let args = json!({"path": path, "content": "{}"});
        let format = crate::subc_format::FormatContext::from_tool_call("write", &args, root);
        let ctx = crate::run_tool_call::ToolCallContext {
            project_root: root.to_path_buf(),
            request_id: "settings-result".into(),
            standard_edit_grammar: true,
            ..Default::default()
        };
        let crate::run_tool_call::ToolCallOutcome::Unary(result) =
            crate::run_tool_call::run_tool_call(
                "write",
                args,
                &format,
                &ctx,
                &self.ctx,
                &|request, _| {
                    for version in versions {
                        let watched = aft_base::settings_notes::watch(path);
                        std::fs::write(path, version).unwrap();
                        if let Some(watched) = watched {
                            watched.wrote(version);
                        }
                    }
                    Response::error(&request.id, "write_failed", "A later step failed.")
                },
                None,
                None,
            );
        assert!(!result.response.success);
        result.text
    }
}

#[tokio::test]
async fn settings_protection_result_only_follows_an_attributed_change_and_daemon_state() {
    let mut service = Service::start();
    let (_watch, corr) = service.watch_protection().await;
    let folder = service._dir.path().join(".cortexkit");
    std::fs::create_dir(&folder).unwrap();
    let settings = folder.join("aft.jsonc");
    let ordinary = service._dir.path().join("aft.jsonc");

    for (state, version, expected) in [
        (None, b"1", 0),
        (Some(true), b"2", 1),
        (Some(false), b"3", 0),
    ] {
        if let Some(on) = state {
            service.announce_protection(corr, on).await;
        }
        let text = service.write_result(&settings, &[version]);
        assert_eq!(
            text.lines().filter(|line| *line == PROTECTION_LINE).count(),
            expected,
            "{text}"
        );
        let (note, body) = service.request().await;
        assert_eq!(body["op"], EDIT_NOTE);
        assert_eq!(body["by"], "tool");
        service.answer(note);
    }

    service.announce_protection(corr, true).await;
    // No write, identical bytes, a rolled-back write, and an ordinary file.
    for (path, versions) in [
        (&settings, &[][..]),
        (&settings, &[&b"3"[..]][..]),
        (&settings, &[&b"4"[..], &b"3"[..]][..]),
        (&ordinary, &[&b"4"[..]][..]),
    ] {
        assert!(!service
            .write_result(path, versions)
            .contains(PROTECTION_LINE));
    }

    {
        use aft_base::settings_notes::{expect_command, take_command};
        let _recording = record(&service.ctx, &service.identity, BindTrust::FirstParty);
        expect_command(&[], &[], std::slice::from_ref(&settings), None);
        let command = take_command().unwrap();
        command.starts();
        std::fs::write(&settings, "changed by a command").unwrap();
        assert!(command.ended());
        assert!(!command.ended(), "the observation is not reported twice");
    }
    let (note, body) = service.request().await;
    assert_eq!(body["op"], EDIT_NOTE);
    assert_eq!(body["by"], "command");
    service.answer(note);

    service.notes.take();
    assert!(!service
        .write_result(&settings, &[b"5"])
        .contains(PROTECTION_LINE));
    assert!(
        service.written.try_recv().is_err(),
        "no extra daemon requests"
    );
}

fn head(agent: &str) -> Value {
    json!({
        "owner": {"kind": "reserved", "module_id": "prefrontal"},
        "ref": "head", "scope_epoch": 3, "kind": "head",
        "attributes": {"agent_id": agent},
        "owner_authorized": true,
    })
}

fn worker() -> Value {
    let owner = json!({"kind": "reserved", "module_id": "prefrontal"});
    json!({
        "owner": owner, "ref": "worker", "scope_epoch": 1, "kind": "worker",
        "attributes": {"agent_id": "agent_of_the_worker"},
        "parent": {"owner": owner, "ref": "head", "scope_epoch": 3},
        "parent_state": "linked",
        "owner_authorized": true,
    })
}

fn note(by: By) -> Note {
    Note {
        path: "/home/you/.config/cortexkit/aft.jsonc".into(),
        before: None,
        after: Some("sha256:12".into()),
        by,
        description: None,
    }
}

#[tokio::test]
async fn settings_note_names_the_agent() {
    let mut service = Service::start();
    let identity = service.with_scope(head("agent_a"));
    service.report(&identity, note(By::Tool));
    let (corr, body) = service.request().await;
    assert_eq!(
        body,
        json!({
            "op": "config.edit_note",
            "path": "/home/you/.config/cortexkit/aft.jsonc",
            "before": null,
            "after": "sha256:12",
            "by": "tool",
            "agent_id": "agent_a",
            "worker": false,
        })
    );
    service.answer(corr);
    let described = Note {
        description: Some("ü".repeat(DESCRIPTION_CHARS + 1)),
        ..note(By::Command)
    };
    service.report(&identity, described);
    let (_, body) = service.request().await;
    assert_eq!(body["by"], "command");
    assert_eq!(body["description"], "ü".repeat(DESCRIPTION_CHARS));
}

#[tokio::test]
async fn settings_note_of_a_worker_names_its_head() {
    let mut service = Service::start();
    let identity = service.with_scope(worker());
    // Its head isn't known yet, so this one names nobody and isn't sent.
    service.report(&identity, note(By::Tool));
    tokio::time::sleep(Duration::from_millis(50)).await;
    service.with_scope(head("agent_a"));
    service.report(&identity, note(By::Command));
    let (_, body) = service.request().await;
    assert_eq!(body["by"], "command");
    assert_eq!(body["agent_id"], "agent_a");
    assert_eq!(body["worker"], true);

    let mut other = worker();
    other["attributes"]["on_behalf_of_agent"] = json!("agent_b");
    let Some(Caller::Worker { scope, works_for }) = Caller::of(&service.with_scope(other)) else {
        panic!("a worker");
    };
    let caller = Caller::Worker { scope, works_for };
    assert_eq!(caller.find(&service.ctx.app()), None, "the two disagree");
}

#[tokio::test]
async fn settings_note_of_a_session_without_an_agent_names_none() {
    let mut service = Service::start();
    service.report(&service.identity, note(By::Tool));
    let (_, body) = service.request().await;
    assert!(body.get("agent_id").is_none());
    assert_eq!(body["worker"], false);

    // Another module's scope: nobody here knows whom it stands for.
    let mut stranger = head("agent_a");
    stranger["owner"]["module_id"] = json!("magic-context");
    assert!(Caller::of(&service.with_scope(stranger)).is_none());
}

#[tokio::test]
async fn settings_notes_require_a_trusted_caller_and_a_live_connection() {
    let trusted = BindTrust::FirstParty;
    let mut service = Service::start();
    assert!(record(&service.ctx, &service.identity, trusted).is_some());
    let untrusted = record(&service.ctx, &service.identity, BindTrust::Untrusted);
    assert!(untrusted.is_none());
    service.notes.take();
    assert!(record(&service.ctx, &service.identity, trusted).is_none());
    // A command that ends now has nobody to tell.
    service.report(&service.identity, note(By::Command));
    assert!(service.written.try_recv().is_err());
}

#[tokio::test]
async fn settings_notes_never_wait_for_the_service() {
    let mut service = Service::start();
    let started = Instant::now();
    // The service answers nothing.
    for _ in 0..WAITING * 3 {
        service.report(&service.identity, note(By::Tool));
    }
    assert!(started.elapsed() < Duration::from_secs(2));
    service.request().await;
    assert!(service.written.try_recv().is_err(), "one at a time");
}
