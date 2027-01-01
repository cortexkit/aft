use super::super::approval::stand_in::{owner_required, ClientSide, Core};
use super::super::tests::{frame, incoming};
use super::*;

/// What a person who used the plugins for months can have in the file.
const PLUGIN_FILE: &str = r#"{
  // An old name, and one from before the plugin had "allow", "ask" and "refuse".
  "semantic_search": true,
  "restrict_to_project_root": false,
  "format_on_edits": true,
  "format_on_edit": true,
  "semantic": {
    "backend": "openai_compatible",
    "base_url": "https://api.example.com/v1",
    "model": "text-embedding-3-small",
    "api_key": "{env:EXAMPLE_API_KEY}"
  },
  "bash": { "detach_on_user_message": false, "env": { "EXAMPLE_FLAG": "1", "HOME_COPY": "{env:HOME}" } }
}"#;

fn schema() -> Arc<Schema> {
    Arc::new(Schema::new(crate::config_live::schema::settings_declaration()).unwrap())
}

fn file(text: &str) -> (tempfile::TempDir, PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("aft.jsonc");
    std::fs::write(&path, text).unwrap();
    (dir, path)
}

fn read(text: &str) -> (Config, String) {
    let (_dir, path) = file(text);
    let own = own_view(&schema(), &path);
    let (_, config) = resolve_user(&own.view).expect("AFT accepts its own reading");
    (config, own.notice.detail)
}

#[test]
fn a_file_from_the_plugins_counts_except_for_its_refused_settings() {
    let (config, notice) = read(PLUGIN_FILE);
    assert!(config.format_on_edit);
    assert!(!config.bash.detach_on_user_message);
    assert_eq!(config.semantic.model, "text-embedding-3-small");
    assert!(config.indexes.semantic);
    assert_eq!(
        notice,
        "AFT doesn't use these settings in its settings file: bash.env.HOME_COPY, semantic.api_key, format_on_edits. Correct or remove them. A key can't stand in this file: save it in the vault and write {vault:<name>} instead."
    );
}

#[test]
fn one_refused_setting_leaves_the_others() {
    for (line, name) in [
        (
            r#""semantic": {"backend": "openai_compatible", "base_url": "https://api.example.com/v1", "model": "m", "api_key": "abc"}"#,
            "semantic.api_key",
        ),
        (r#""my_note": "x""#, "my_note"),
        (
            r#""formatter_timeout_secs": "soon""#,
            "formatter_timeout_secs",
        ),
        (r#""disabled_tools": ["aft_move", 7]"#, "disabled_tools.1"),
        (r#""views": {"enabled": true}"#, "views"),
        (
            r#""harnesses": {"opencode": {"my_note": 1}}"#,
            "harnesses.opencode.my_note",
        ),
    ] {
        let (config, notice) = read(&format!("{{ {line}, \"format_on_edit\": true }}"));
        assert!(config.format_on_edit, "{line}");
        assert!(notice.contains(&format!(": {name}.")), "{line}: {notice}");
        assert!(
            !notice.contains("abc"),
            "a value in the health line: {notice}"
        );
    }
}

#[test]
fn a_refused_limit_counts_as_the_strictest_one() {
    use crate::config::{SandboxMode, SandboxRoles};
    let strict = SandboxRoles {
        head: SandboxMode::Strict,
        worker: SandboxMode::Strict,
    };
    for text in [
        r#"{"sandbox": {"profile": {"head": "strikt", "worker": "off"}}}"#,
        r#"{"sandbox": {"profil": {"head": "strict"}, "profile": {"head": "off"}}}"#,
        r#"{"sandbox": {"profile": {"head": "off"}, "write_deny": [5]}}"#,
        "{ not json",
    ] {
        let (config, _) = read(text);
        assert_eq!(config.sandbox.profile, strict, "{text}");
    }
    // The other settings survive a limit that is wrong in a coding app's block.
    let (config, notice) = read(
        r#"{"format_on_edit": true, "harnesses": {"runner": {"sandbox": {"read_deny": [5]}, "format_on_edit": true}}}"#,
    );
    assert_eq!(config.sandbox.profile, strict);
    assert!(config.format_on_edit, "{notice}");
    assert!(
        notice.contains(": harnesses.runner.sandbox.read_deny.0."),
        "{notice}"
    );
    let (config, _) = read(r#"{"file_access": {"outside_project": "never"}}"#);
    assert_eq!(
        config.file_access.outside_project,
        crate::config::OutsideProject::Refuse,
        "a refused word opened the computer"
    );
    // A closed path stays closed when it isn't written as a list.
    let (config, _) = read(r#"{"my_note": 1, "sandbox": {"read_deny": "/data/private"}}"#);
    assert_eq!(config.sandbox.read_deny, [PathBuf::from("/data/private")]);
    // A limit that the service accepts stays as the person set it.
    let (config, _) = read(r#"{"my_note": 1, "sandbox": {"profile": {"head": "credentials"}}}"#);
    assert_eq!(config.sandbox.profile.head, SandboxMode::Credentials);
}

/// In a served view: a setting of the file that the service left out.
const LEFT_OUT: &str = "<left out>";

/// The view with these settings, without the ones that are [`LEFT_OUT`].
fn served_view(mut effective: Value, status: ConfigStatus) -> ConfigView {
    let mut left_out = Vec::new();
    effective.as_object_mut().unwrap().retain(|name, value| {
        let used = value != LEFT_OUT;
        if !used {
            left_out.push(subc_protocol::config::ConfigLeftOut::new(
                format!("/{name}"),
                subc_protocol::config::ConfigLayer::User,
                subc_protocol::config::left_out_codes::UNKNOWN,
                "This version doesn't know this setting, so it isn't used.",
            ));
        }
        used
    });
    let mut view = ConfigView::new(0, effective, Default::default(), vec![], status);
    view.left_out = left_out;
    view
}

/// A service that answers `config.get` from `views` in order, `None` standing
/// for a refused file.
async fn start(
    path: &Path,
    approval: Option<bool>,
    views: Vec<Option<Value>>,
) -> (Arc<Session>, Arc<AppContext>, Vec<String>) {
    start_with(Core::Older, path, Says::AtOnce(approval), views).await
}

/// How the service says whether settings approval is on.
#[derive(Clone, Copy)]
enum Says {
    /// `None` is an answer that doesn't say it.
    AtOnce(Option<bool>),
    /// To the question, this long after it.
    Late(Duration, bool),
    /// By the watch alone. The question stays without an answer.
    ByWatch(bool),
    Never,
}

async fn start_with(
    core: Core,
    path: &Path,
    says: Says,
    views: Vec<Option<Value>>,
) -> (Arc<Session>, Arc<AppContext>, Vec<String>) {
    let _env = crate::test_env::process_env_lock();
    let (writer, mut written) = mpsc::channel(16);
    let (incoming_tx, mut incoming_rx) = mpsc::channel(16);
    let replies = readiness::PendingControlReplies::default();
    let metrics = Arc::new(DispatchPathMetrics::new());
    let control = readiness::DaemonControl::new(
        writer.clone(),
        metrics.clone(),
        PROTOCOL_VERSION,
        vec![],
        vec![],
        replies.clone(),
        2,
    );
    let (questions, mut client_questions) = mpsc::unbounded_channel();
    let client = ClientSide::start(questions);
    control.approval_line.allow_client(&client.connection_file);
    let modules = |approval: Option<bool>| {
        let mut reply = json!({"op": "config.modules", "modules": []});
        if let Some(on) = approval {
            reply["stamped"] = json!(on);
        }
        reply
    };
    let ctx = crate::subc::test_support::test_ctx();
    let declaration = ConfigDeclareRequest::new(
        crate::config_live::schema::settings_declaration(),
        path.to_str().unwrap(),
        vec![],
    );
    let boot = startup::drive_first_view(
        &control,
        &ctx,
        (
            Some((
                declaration,
                Schema::new(crate::config_live::schema::settings_declaration()).unwrap(),
            )),
            false,
        ),
        &mut incoming_rx,
        &replies,
        &writer,
        &metrics,
    );
    let mut asked = Vec::new();
    let mut views = views.into_iter();
    let service = async {
        loop {
            let (corr, request) = tokio::select! {
                own = written.recv() => {
                    let own = own.unwrap();
                    // The end of a watch is a frame without a body.
                    if own.header.ty != FrameType::Request {
                        continue;
                    }
                    let body: Value = serde_json::from_slice(&own.body).unwrap();
                    (own.header.corr, body)
                }
                Some(question) = client_questions.recv() => {
                    assert_eq!(question.body["op"], "config.modules");
                    asked.push("config.modules as a client".into());
                    let Says::AtOnce(approval) = says else {
                        panic!("only the own connection answers late here");
                    };
                    assert!(question.answer(FrameType::Response, modules(approval)));
                    continue;
                }
            };
            let op = request["op"].as_str().unwrap().to_owned();
            let reply = match op.as_str() {
                "config.get" => match views.next().expect("one more config.get than expected") {
                    Some(effective) => frame(
                        FrameType::Response,
                        corr,
                        json!(ConfigGetReply::new(
                            Some(served_view(effective, ConfigStatus::Unstamped)),
                            None,
                        )),
                    ),
                    None => frame(
                        FrameType::Error,
                        corr,
                        json!(ErrorBody::new("value_invalid", "refused")),
                    ),
                },
                "config.declare" => frame(
                    FrameType::Response,
                    corr,
                    serde_json::from_str(include_str!(
                        "../../../../../aft/tests/fixtures/settings_wire/config_declare_reply.json"
                    ))
                    .unwrap(),
                ),
                "config.modules" => match (core, says) {
                    (Core::Older, _) => frame(FrameType::Error, corr, owner_required()),
                    (_, Says::AtOnce(approval)) => {
                        frame(FrameType::Response, corr, modules(approval))
                    }
                    (_, Says::Late(after, on)) => {
                        let (incoming_tx, reply) = (incoming_tx.clone(), modules(Some(on)));
                        tokio::spawn(async move {
                            tokio::time::sleep(after).await;
                            let reply = frame(FrameType::Response, corr, reply);
                            incoming(&incoming_tx, reply).await;
                        });
                        asked.push(op);
                        continue;
                    }
                    (_, Says::ByWatch(_) | Says::Never) => {
                        asked.push(op);
                        continue;
                    }
                },
                "config.watch" => {
                    asked.push(op);
                    if let Says::ByWatch(on) = says {
                        let state = json!({
                            "op": "config.watch", "event": "resync", "modules": [], "stamped": on
                        });
                        let state = frame(FrameType::StreamData, corr, state);
                        incoming(&incoming_tx, state).await;
                    }
                    continue;
                }
                op => frame(FrameType::Response, corr, json!({"op": op})),
            };
            asked.push(op);
            incoming(&incoming_tx, reply).await;
        }
    };
    let session = tokio::select! {
        session = tokio::time::timeout(Duration::from_secs(30), boot) => session,
        () = service => unreachable!(),
    }
    .expect("AFT didn't start")
    .unwrap()
    .ok()
    .expect("a session");
    (session, ctx, asked)
}

fn health(session: &Session) -> Option<String> {
    let mut report = subc_protocol::session::HealthReport::ok();
    let _ = note_health(&mut report, Some(session));
    assert_eq!(report.status, subc_protocol::session::HealthStatus::Ok);
    report.detail
}

#[tokio::test]
async fn old_names_are_rewritten_and_the_service_is_asked_again() {
    let (dir, path) = file(r#"{"semantic_search": true, "format_on_edit": true}"#);
    let data = dir.path().join("data");
    std::fs::create_dir(&data).unwrap();
    // The copy of the old file goes into AFT's data folder.
    let _storage = crate::test_env::without_storage_override();
    std::env::set_var("AFT_STORAGE_DIR", &data);
    let served = json!({"format_on_edit": true});
    let (session, ctx, asked) = start(&path, Some(false), vec![None, Some(served)]).await;
    assert!(ctx.config_unpinned().format_on_edit);
    assert_eq!(health(&session), None);
    let text = std::fs::read_to_string(&path).unwrap();
    assert!(
        !text.contains("semantic_search") && text.contains("indexes"),
        "{text}"
    );
    assert_eq!(
        asked[..4],
        [
            "config.declare",
            "config.get",
            "config.modules",
            "config.modules as a client",
        ]
    );
    assert_eq!(asked[4], "config.get");
}

/// A newer service doesn't refuse the file for an old name. It uses the rest,
/// and the setting would silently have its standard value.
#[tokio::test]
async fn old_names_that_the_service_leaves_out_are_rewritten() {
    let (dir, path) = file(r#"{"semantic_search": false, "format_on_edit": true}"#);
    let data = dir.path().join("data");
    std::fs::create_dir(&data).unwrap();
    let _storage = crate::test_env::without_storage_override();
    std::env::set_var("AFT_STORAGE_DIR", &data);
    let views = vec![
        Some(json!({"format_on_edit": true, "semantic_search": LEFT_OUT})),
        Some(json!({"format_on_edit": true, "indexes": {"semantic": false}})),
    ];
    let (session, ctx, asked) = start(&path, Some(false), views).await;
    assert!(ctx.config_unpinned().format_on_edit);
    assert!(!ctx.config_unpinned().indexes.semantic);
    assert_eq!(health(&session), None);
    let text = std::fs::read_to_string(&path).unwrap();
    assert!(
        !text.contains("semantic_search") && text.contains("indexes"),
        "{text}"
    );
    assert_eq!(asked[..3], ["config.declare", "config.get", "config.get"]);
}

#[tokio::test]
async fn a_setting_that_the_service_leaves_out_is_named() {
    let text = r#"{"my_note": 1, "format_on_edit": true}"#;
    let (_dir, path) = file(text);
    let views = vec![Some(json!({"format_on_edit": true, "my_note": LEFT_OUT}))];
    let (session, ctx, _) = start(&path, Some(false), views).await;
    assert!(ctx.config_unpinned().format_on_edit);
    assert!(health(&session).unwrap().contains(": my_note."));
    assert_eq!(std::fs::read_to_string(&path).unwrap(), text);
}

/// An old name counts without a rewrite, too: in a write-protected folder, or
/// when somebody writes it while AFT runs. With approval on, AFT takes the view
/// and leaves the file alone.
#[tokio::test]
async fn a_left_out_old_name_counts_only_while_approval_is_off() {
    let text = r#"{"semantic_search": false, "format_on_edit": true}"#;
    let (_dir, path) = file(text);
    let file = path.to_str().unwrap();
    let served = json!({"format_on_edit": true, "semantic_search": LEFT_OUT});

    let approved = served_view(served.clone(), ConfigStatus::Active);
    assert!(!renamed_left_out(&approved, file).await);
    let unapproved = served_view(served, ConfigStatus::Unstamped);
    for (view, semantic) in [(approved, true), (unapproved, false)] {
        let (view, notice) = usable(view, file, &schema()).await;
        let (_, config) = resolve_user(&view).ok().unwrap();
        assert_eq!(config.indexes.semantic, semantic);
        assert!(config.format_on_edit);
        assert!(notice.is_none());
    }
    assert_eq!(std::fs::read_to_string(&path).unwrap(), text);
}

#[tokio::test]
async fn a_service_that_answers_on_the_own_connection_gets_no_client_connection() {
    let (_dir, path) = file(r#"{"my_note": 1, "format_on_edit": true}"#);
    let (session, ctx, asked) = start_with(
        Core::Since25_47,
        &path,
        Says::AtOnce(Some(false)),
        vec![None],
    )
    .await;
    assert!(ctx.config_unpinned().format_on_edit);
    assert!(health(&session).unwrap().contains("my_note"));
    assert!(asked.iter().any(|op| op == "config.modules"));
    assert!(!asked.iter().any(|op| op == "config.modules as a client"));
}

#[tokio::test]
async fn aft_starts_with_a_file_that_the_service_refuses() {
    let text = r#"{"my_note": 1, "format_on_edit": true}"#;
    let (_dir, path) = file(text);
    let (session, ctx, _) = start(&path, Some(false), vec![None]).await;
    assert!(ctx.config_unpinned().format_on_edit);
    assert!(health(&session).unwrap().contains("my_note"));
    assert_eq!(std::fs::read_to_string(&path).unwrap(), text);

    let mut report = subc_protocol::session::HealthReport::ok();
    report.metrics = Some(json!({}));
    let notice = note_health(&mut report, Some(&session));
    assert_eq!(notice.reason, Some(Reason::SettingsEntriesSkipped));
    assert!(!notice.reason.unwrap().text().contains("my_note"));
    assert_eq!(
        notice.skipped,
        Some(cortexkit_causes::Value::names(["my_note"], 1))
    );
    assert_eq!(report.status, subc_protocol::session::HealthStatus::Ok);
    assert_eq!(
        report.metrics.as_ref().unwrap()["settings"]["file_refused"],
        true
    );

    report.status = subc_protocol::session::HealthStatus::Degraded;
    report.detail = Some("index storage is full".into());
    assert_eq!(
        note_health(&mut report, Some(&session)).reason,
        notice.reason
    );
    let detail = report.detail.unwrap();
    assert!(detail.starts_with("index storage is full\n"), "{detail}");
    assert!(detail.contains("my_note"));
}

/// The service's check lets some values pass that AFT refuses, such as a
/// variable that would load code into every program.
#[tokio::test]
async fn a_value_that_only_aft_refuses_leaves_the_rest_in_force() {
    let text = r#"{"format_on_edit": true, "sandbox": {"profile": {"head": "standard"}}, "bash": {"env": {"NODE_OPTIONS": "--require ./x.js", "EXAMPLE_FLAG": "1"}}}"#;
    let (_dir, path) = file(text);
    let schema = schema();
    let served =
        view_of(&schema, &serde_json::from_str(text).unwrap()).expect("the service serves it");
    assert!(resolve_user(&served).is_err());
    let (session, ctx, asked) =
        start(&path, Some(false), vec![Some(served.effective.clone())]).await;
    assert!(ctx.config_unpinned().format_on_edit);
    assert_eq!(
        ctx.config_unpinned().sandbox.profile.head,
        crate::config::SandboxMode::Standard
    );
    let env = &ctx.config_unpinned().bash.env;
    assert_eq!(env.get("EXAMPLE_FLAG").map(String::as_str), Some("1"));
    assert!(!env.contains_key("NODE_OPTIONS"));
    assert!(health(&session)
        .unwrap()
        .contains(": bash.env.NODE_OPTIONS."));
    assert_eq!(asked[..2], ["config.declare", "config.get"]);
}

#[tokio::test]
async fn an_unapproved_file_is_not_read_while_approval_is_on_or_unknown() {
    let (_dir, path) = file(
        r#"{"my_note": 1, "format_on_edit": true, "semantic_search": true, "sandbox": {"profile": {"head": "off"}}}"#,
    );
    let before = std::fs::read(&path).unwrap();
    for approval in [Some(true), None] {
        let (session, ctx, _) = start(&path, approval, vec![None]).await;
        let config = ctx.config_unpinned();
        assert!(!config.format_on_edit);
        assert_eq!(
            config.sandbox.profile.head,
            crate::config::SandboxMode::Strict
        );
        assert!(health(&session).unwrap().contains("standard settings"));
        let mut report = subc_protocol::session::HealthReport::ok();
        assert_eq!(
            note_health(&mut report, Some(&session)).reason,
            Some(Reason::SettingsFileUnread)
        );
        assert_eq!(report.status, subc_protocol::session::HealthStatus::Ok);
        assert_eq!(std::fs::read(&path).unwrap(), before);
    }
}

#[test]
fn health_summary_settings_names_do_not_leak_paths_and_stay_bounded() {
    let mut skipped = vec![
        "/folder~1private".into(),
        "/C:\\work".into(),
        "/path\nname".into(),
    ];
    skipped.extend((0..25).map(|i| format!("/settings/key_{i}")));
    let cortexkit_causes::Value::Names { names, total } = skipped_names(&skipped) else {
        panic!("expected a names value");
    };
    assert_eq!(total, 28);
    assert_eq!(
        names,
        (0..20)
            .map(|i| format!("settings.key_{i}"))
            .collect::<Vec<_>>()
    );
}

/// On a busy computer the answer takes longer than usual. AFT then starts later
/// but with every setting, also one that it applies only at its start.
#[tokio::test(start_paused = true)]
async fn a_late_answer_at_the_start_still_counts() {
    let (_dir, path) =
        file(r#"{"my_note": 1, "format_on_edit": true, "disabled_tools": ["aft_move"]}"#);
    for (says, seconds) in [
        (Says::Late(Duration::from_secs(3), false), 3),
        (Says::ByWatch(false), 2),
    ] {
        let started = tokio::time::Instant::now();
        let (session, ctx, asked) = start_with(Core::Since25_47, &path, says, vec![None]).await;
        assert_eq!(started.elapsed().as_secs(), seconds);
        let config = ctx.config_unpinned();
        assert!(config.format_on_edit);
        assert_eq!(config.disabled_tools.len(), 1);
        assert_eq!(config.sandbox.profile, Config::default().sandbox.profile);
        assert!(health(&session).unwrap().contains("my_note"));
        let questions = asked.iter().filter(|op| *op == "config.modules");
        assert_eq!(questions.count(), 1, "{asked:?}");
    }
    let says = Says::Late(Duration::from_secs(3), true);
    let (session, ctx, _) = start_with(Core::Since25_47, &path, says, vec![None]).await;
    assert!(!ctx.config_unpinned().format_on_edit);
    assert!(health(&session).unwrap().contains("standard settings"));
}

#[tokio::test(start_paused = true)]
async fn the_start_waits_ten_seconds_at_most_for_the_answer() {
    let (_dir, path) = file(r#"{"my_note": 1, "format_on_edit": true}"#);
    let started = tokio::time::Instant::now();
    let (session, ctx, _) = start_with(Core::Since25_47, &path, Says::Never, vec![None]).await;
    assert_eq!(started.elapsed().as_secs(), 10);
    let config = ctx.config_unpinned();
    assert!(!config.format_on_edit);
    assert_eq!(
        config.sandbox.profile.head,
        crate::config::SandboxMode::Strict
    );
    assert!(health(&session).unwrap().contains("standard settings"));
}

#[test]
fn a_refusal_names_the_setting_and_never_a_value() {
    for (message, detail, named) in [
        (
            "aft: /semantic/api_key",
            None,
            "value_invalid: /semantic/api_key",
        ),
        (
            "refused",
            Some(json!({"pointer": "/my_note"})),
            "value_invalid: /my_note",
        ),
        ("aft: ", None, "value_invalid"),
        (
            "aft: /my_note has the value sample-key",
            None,
            "value_invalid",
        ),
        (
            "sample-key",
            Some(json!({"value": "sample-key"})),
            "value_invalid",
        ),
        ("", Some(json!({"pointer": "sample-key"})), "value_invalid"),
    ] {
        let mut refusal = ErrorBody::new("value_invalid", message);
        refusal.detail = detail;
        let error = readiness::ControlError::Refused {
            message: refused_setting(&refusal).unwrap_or_default(),
            code: refusal.code,
            detail: refusal.detail,
        };
        assert_eq!(error.to_string(), named);
    }
}
