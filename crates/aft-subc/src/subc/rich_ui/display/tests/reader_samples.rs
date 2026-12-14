//! Record the provider-owned views and wire bodies that Occipital replays.
//!
//! This is deliberately an ignored test: it executes native handlers and writes
//! a reviewable sample set instead of asserting a committed fixture.
use super::*;
use crate::bash_background::persistence::{read_task, resolve_task};
use crate::bash_background::registry::ShellSnapshotCache;
use crate::subc::tool_views::{checker, current, has_bash_tail, notice_view_pins, view, SHIPPED};
use cortexkit_role_tool_display::schema::{validate_completion, validate_detail, validate_record};
use cortexkit_role_tool_display::{validate_write, DisplayWrite};
use occipital_lang::{Profile, Tree, TreeNode, TreeValue};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

#[path = "reader_samples/catalog.rs"]
mod catalog;

const COMMIT: &str = "2420df8c960357d7a80405ed4a65dad8b8ea7f42";
const CATALOG: &str = "sha256:91c70fc8da7937f8c1acfa4d7b41c0ac4a716fde3a224d14124b65bcaaedc0e1";
const TEST_NAME: &str =
    "subc::rich_ui::display::tests::reader_samples::record_aft_provider_views_v3";

#[derive(Clone)]
struct RecordedWrite {
    kind: DisplayKind,
    body: Value,
    frame: Vec<u8>,
}

struct RecordedCase {
    name: &'static str,
    tool: &'static str,
    input: Value,
    writes: Vec<RecordedWrite>,
}

impl RecordedCase {
    fn new(
        name: &'static str,
        tool: &'static str,
        input: Value,
        publications: Vec<Publication>,
    ) -> Self {
        let mut outbox = Outbox::new();
        let now = Instant::now();
        let mut writes = Vec::new();
        for publication in publications {
            assert!(
                outbox.admit(
                    publication.identity.clone(),
                    publication.kind.clone(),
                    publication.body,
                    &outbox::ceilings(),
                    now,
                ),
                "{name}: production outbox rejected {:?}",
                publication.kind
            );
            let entry = outbox
                .pop_due(now)
                .expect("admitted display write is immediately due");
            let write = validate_frame(name, &entry.frame);
            assert_eq!(write.kind, publication.kind, "{name}: frame kind changed");
            assert_eq!(write.call_key, name, "{name}: call key changed");
            writes.push(RecordedWrite {
                kind: publication.kind,
                body: Value::Object(write.body),
                frame: entry.frame,
            });
        }
        Self {
            name,
            tool,
            input,
            writes,
        }
    }

    fn body(&self, kind: DisplayKind) -> Option<&Value> {
        self.writes
            .iter()
            .find(|write| write.kind == kind)
            .map(|write| &write.body)
    }

    fn sample(&self) -> Value {
        let detail = self
            .body(DisplayKind::Detail)
            .cloned()
            .unwrap_or(Value::Null);
        let running = self.name == "bash-running";
        json!({
            "input": self.input,
            "record": self.body(DisplayKind::Record).cloned().unwrap_or(Value::Null),
            "completion": self.body(DisplayKind::Completion).cloned().unwrap_or(Value::Null),
            "detail": detail,
            // Leave reader output and live Shells data unset. The Bash page
            // must draw its fallback from the persisted display detail.
            "callPhase": if running { "running" } else { "answered" },
            "isError": self.tool == "bash" && self.name == "bash-failed",
        })
    }
}

fn validate_frame(case: &str, bytes: &[u8]) -> DisplayWrite {
    let envelope: Value = serde_json::from_slice(bytes).expect("canonical display request is JSON");
    assert_eq!(envelope["name"], "display.write", "{case}: wrong request");
    let write: DisplayWrite = serde_json::from_value(envelope["arguments"].clone())
        .unwrap_or_else(|error| panic!("{case}: invalid display.write arguments: {error}"));
    validate_write(&write, &outbox::ceilings()).unwrap_or_else(|error| {
        panic!("{case}: display store refuses {:?}: {error:?}", write.kind)
    });
    let manifest = view(&write.schema_pin)
        .unwrap_or_else(|| panic!("{case}: no served view for {}", write.schema_pin));
    let result = match write.kind {
        DisplayKind::Record => validate_record(&write.body, &manifest.record_schema),
        DisplayKind::Completion => validate_completion(&write.body, &manifest.record_schema),
        DisplayKind::Detail => validate_detail(&write.body),
        other => panic!("{case}: unsupported display write kind {other:?}"),
    };
    if let Err(error) = result {
        panic!(
            "{case}: {:?} has a field that does not fit {}: {error:?}; body={}; record_schema={}",
            write.kind,
            write.schema_pin,
            json!(write.body),
            json!(manifest.record_schema),
        );
    }
    write
}

fn current_pin(tool: &str) -> String {
    SHIPPED
        .keys()
        .find(|pin| {
            if tool == "bash" {
                has_bash_tail(pin)
            } else {
                pin.starts_with(&format!("tp1:{tool}:"))
            }
        })
        .unwrap_or_else(|| panic!("no current display pin for {tool}"))
        .clone()
}

fn hashline_pin() -> String {
    crate::subc::tool_provider::versions::current_pin_tools()
        .find(|tool| tool.name == "edit" && tool.input_schema["properties"].get("patch").is_some())
        .expect("current hashline edit tool")
        .schema_pin()
        .encode()
        .unwrap()
}

fn native_context(root: &Path) -> Arc<crate::context::AppContext> {
    let ctx = crate::subc::test_support::test_ctx();
    ctx.update_config(|config| {
        config.project_root = Some(root.into());
        config.storage_dir = Some(root.join("storage"));
        config.format_on_edit = false;
        config.experimental_bash_background = true;
    });
    ctx
}

fn native_principal(root: &Path, session: &str) -> crate::sandbox_spawn::AuthenticatedPrincipal {
    let root = crate::path_identity::ProjectRootId::from_path(root).unwrap();
    let mut route = crate::subc::test_support::route_identity(&root, session);
    let data = Arc::get_mut(&mut route.0).unwrap();
    data.role = crate::subc::tool_provider::RouteRole::ToolProviderV1;
    if let crate::sandbox_spawn::AuthenticatedPrincipal::RouteBind { principal_id, .. } =
        &mut data.spawn_principal
    {
        *principal_id = Some("reserved:broca".into());
    }
    data.spawn_principal.clone()
}

fn request(command: &str, session: &str, params: Value) -> crate::protocol::RawRequest {
    serde_json::from_value(json!({
        "id": format!("reader-sample-{command}"),
        "command": command,
        "session_id": session,
        "params": params,
    }))
    .unwrap()
}

fn direct_request(command: &str, session: &str, params: Value) -> crate::protocol::RawRequest {
    let mut request = json!({
        "id": format!("reader-sample-{command}"),
        "command": command,
        "session_id": session,
    });
    request
        .as_object_mut()
        .unwrap()
        .extend(params.as_object().expect("native parameters").clone());
    serde_json::from_value(request).unwrap()
}

fn invoke_bash(
    case: &'static str,
    input: Value,
    background: bool,
) -> (
    Fixture,
    Arc<crate::context::AppContext>,
    crate::protocol::Response,
) {
    let session = format!("reader-sample-{case}");
    let f = fixture_with_call("bash", case, Some(current_pin("bash")), input.clone());
    let ctx = native_context(f._dir.path());
    let principal = native_principal(f._dir.path(), &session);
    let mut params = input;
    params["background"] = json!(background);
    params["compressed"] = json!(false);
    let request = request("bash", &session, params);
    let active = enter(Some(&f.key));
    let response = crate::sandbox_spawn::with_authenticated_principal(principal, || {
        crate::commands::bash::handle(&request, &ctx)
    });
    assert!(response.success, "{case}: native bash failed: {response:?}");
    ctx.bash_background().capture_display_reply(&response.data);
    handler_ready(Some(&f.key), &response);
    reply(&f.key, false, false, None);
    drop(active);
    (f, ctx, response)
}

fn task_id(response: &crate::protocol::Response) -> &str {
    response.data["task_id"]
        .as_str()
        .unwrap_or_else(|| panic!("background bash reply has no task id: {response:?}"))
}

fn wait_terminal(
    ctx: &Arc<crate::context::AppContext>,
    session: &str,
    task: &str,
) -> (
    crate::bash_background::persistence::PersistedTask,
    crate::bash_background::persistence::ResolvedTask,
) {
    let storage = crate::bash_background::task_storage_dir(ctx);
    let layout = resolve_task(&storage, session, task).unwrap();
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let metadata = read_task(&layout.paths.json).unwrap();
        if metadata.is_terminal() {
            return (metadata, layout);
        }
        assert!(Instant::now() < deadline, "{task} did not finish");
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn completion_frame(
    ctx: &Arc<crate::context::AppContext>,
    task: &str,
) -> crate::protocol::PushFrame {
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        if let Some(completion) = ctx
            .bash_background()
            .drain_completions()
            .into_iter()
            .find(|completion| completion.task_id == task)
        {
            return completion.into_push_frame();
        }
        assert!(Instant::now() < deadline, "no completion frame for {task}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn finish_background(
    case: &'static str,
    tool_input: Value,
    _f: Fixture,
    ctx: Arc<crate::context::AppContext>,
    response: crate::protocol::Response,
) -> (RecordedCase, crate::subc::rich_ui::notices::PullRecord) {
    let session = format!("reader-sample-{case}");
    let task = task_id(&response).to_owned();
    let (metadata, layout) = wait_terminal(&ctx, &session, &task);
    let stdout = std::fs::read_to_string(&layout.paths.stdout).unwrap();
    let stderr = std::fs::read_to_string(&layout.paths.stderr).unwrap();
    // A reply that already observed the terminal state has already emitted its
    // completion. Otherwise replay the launch-time claim on this thread: a
    // background observer may have marked a delivery attempt, while the
    // sample's sink lives on the thread that recorded the launch publication.
    if !publications()
        .iter()
        .any(|publication| publication.kind == DisplayKind::Completion)
    {
        let mut display = metadata
            .display
            .clone()
            .expect("background display capture");
        display.attempted = false;
        bash_terminal(
            &display,
            terminal_bodies(&metadata, &stdout, &stderr),
            &task,
            metadata.duration_ms,
        );
    }
    let frame = completion_frame(&ctx, &task);
    let notice = crate::subc::rich_ui::notices::for_awaited_work(
        ctx.bash_background(),
        &frame,
        &metadata,
        crate::bash_background::persistence::unix_millis(),
    )
    .expect("background completion produces a notice record");
    (
        RecordedCase::new(case, "bash", tool_input, publications()),
        notice,
    )
}

fn background_case(
    name: &'static str,
    command: &str,
    description: &str,
) -> (RecordedCase, crate::subc::rich_ui::notices::PullRecord) {
    let input =
        json!({"command":command,"description":description,"background":true,"compressed":false});
    let (f, ctx, response) = invoke_bash(name, input.clone(), true);
    finish_background(name, input, f, ctx, response)
}

fn running_case() -> RecordedCase {
    let name = "bash-running";
    let session = "reader-sample-bash-running";
    let input = json!({
        "command":"printf 'synthetic live output\\n'; sleep 30",
        "description":"Emit synthetic output and wait for the running sample",
        "background":true,
        "compressed":false
    });
    let (_f, ctx, response) = invoke_bash(name, input.clone(), true);
    let task = task_id(&response).to_owned();
    wait_for_shell_output(&ctx, &task, 1, 0);
    let case = RecordedCase::new(name, "bash", input, publications());
    assert_eq!(
        case.body(DisplayKind::Record).unwrap()["phase"],
        "background_started"
    );
    assert!(case.body(DisplayKind::Completion).is_none());
    // Cleanup is not part of the running sample. Stop it only after the exact
    // pre-completion publications have been copied into production wire frames.
    TEST_SINK.with(|sink| sink.replace(None));
    let _ = ctx.bash_background().kill(&task, session);
    wait_terminal(&ctx, session, &task);
    case
}

fn wait_for_shell_output(
    ctx: &crate::context::AppContext,
    task: &str,
    stdout_bytes: usize,
    stderr_bytes: usize,
) {
    let deadline = Instant::now() + Duration::from_secs(30);
    let mut cache = ShellSnapshotCache::default();
    loop {
        let snapshots = ctx
            .bash_background()
            .shell_snapshots_cached(&mut cache, |_| true);
        if snapshots.iter().any(|snapshot| {
            snapshot.metadata.task_id == task
                && snapshot.stdout >= stdout_bytes as u64
                && snapshot.stderr >= stderr_bytes as u64
        }) {
            return;
        }
        assert!(Instant::now() < deadline, "live output was not captured");
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn stopped_case() -> RecordedCase {
    let input = json!({
        "command":"printf 'synthetic output before stop\\n'; printf 'synthetic stderr before stop\\n' >&2; sleep 30",
        "description":"Wait until the person stops this synthetic command",
        "background":true,
        "compressed":false
    });
    let (f, ctx, response) = invoke_bash("bash-stopped", input.clone(), true);
    let task = task_id(&response).to_owned();
    wait_for_shell_output(
        &ctx,
        &task,
        "synthetic output before stop\n".len(),
        "synthetic stderr before stop\n".len(),
    );
    let stop = ctx
        .bash_background()
        .shell_reader(&task)
        .expect("live shell reader")
        .stop_by_person()
        .expect("stop the live task");
    assert!(
        matches!(
            stop,
            crate::bash_background::registry::ShellStop::Stopped
                | crate::bash_background::registry::ShellStop::AlreadyFinished
        ),
        "unexpected person-stop outcome: {stop:?}"
    );
    finish_background("bash-stopped", input, f, ctx, response).0
}

fn file_case(
    name: &'static str,
    tool: &'static str,
    input: Value,
    before: &[(&str, &str)],
) -> RecordedCase {
    let f = fixture_with_call(tool, name, Some(current_pin(tool)), input.clone());
    let root = f._dir.path();
    if matches!(tool, "edit" | "write") {
        let target = root.join(input["path"].as_str().unwrap());
        std::fs::create_dir_all(target.parent().unwrap()).unwrap();
    }
    for (path, contents) in before {
        let path = root.join(path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, contents).unwrap();
    }
    let ctx = native_context(root);
    let mut params = match tool {
        "edit" => json!({"file":root.join(input["path"].as_str().unwrap()),"edits":input["edits"]}),
        "write" => {
            json!({"file":root.join(input["path"].as_str().unwrap()),"content":input["content"]})
        }
        "apply_patch" => json!({"patch_text":input["patchText"]}),
        _ => unreachable!(),
    };
    params["id"] = json!(name);
    params["command"] = json!(match tool {
        "edit" => "batch",
        other => other,
    });
    let request: crate::protocol::RawRequest = serde_json::from_value(params).unwrap();
    let active = enter(Some(&f.key));
    let response = match tool {
        "edit" => crate::commands::batch::handle_batch(&request, &ctx),
        "write" => crate::commands::write::handle_write(&request, &ctx),
        "apply_patch" => crate::commands::apply_patch::handle_apply_patch(&request, &ctx),
        _ => unreachable!(),
    };
    assert!(
        response.success,
        "{name}: native handler failed: {response:?}"
    );
    handler_ready(Some(&f.key), &response);
    reply(&f.key, false, false, None);
    drop(active);
    RecordedCase::new(name, tool, input, publications())
}

fn hashline_case(name: &'static str, edits: &[(&str, &str, &str)]) -> RecordedCase {
    let session = format!("reader-sample-{name}");
    let project = crate::subc::test_support::test_root(name);
    let root = project.1.as_path();
    let ctx = native_context(root);
    let registration = ctx.hashline_bindings().register(
        root,
        session.clone(),
        crate::hashline::integration::RegistrationRequest {
            configured_enabled: true,
            edit_slot_survives: true,
            read_slot_survives: true,
        },
    );
    assert!(registration.effective);
    let sections = edits
        .iter()
        .map(|(path, before, operation)| {
            let source = root.join(path);
            std::fs::write(&source, before).unwrap();
            let read = direct_request(
                "read",
                &session,
                json!({"file":source,"_hashline_requested_path":path}),
            );
            let tagged = crate::commands::read::handle_read(&read, &ctx);
            assert!(tagged.success, "{name}: hashline read failed: {tagged:?}");
            let tag = tagged.data["hashline_tag"].as_str().expect("hashline tag");
            format!("[{path}#{tag}]\n{operation}")
        })
        .collect::<Vec<_>>();
    let input = json!({"patch":sections.join("\n")});
    // The tagged reads and display route must use the same project so AFT can
    // publish the relative paths instead of marking the files outside_project.
    let f = fixture_with_call_in_root("edit", name, Some(hashline_pin()), input.clone(), project);
    let active = enter(Some(&f.key));
    let response = crate::commands::hashline::handle_edit(
        &direct_request("hashline_edit", &session, input.clone()),
        &ctx,
    );
    assert!(
        response.success,
        "{name}: hashline edit failed: {response:?}"
    );
    handler_ready(Some(&f.key), &response);
    reply(&f.key, false, false, None);
    drop(active);
    RecordedCase::new(name, "edit", input, publications())
}

fn read_case() -> RecordedCase {
    let name = "read-30-lines";
    let (dir, root) = crate::subc::test_support::test_root(name);
    let path = root.as_path().join("src/thirty.txt");
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let contents = (1..=30)
        .map(|line| format!("synthetic line {line}\n"))
        .collect::<String>();
    std::fs::write(&path, contents).unwrap();
    let ctx = native_context(root.as_path());
    let input = json!({"path":"src/thirty.txt","startLine":1,"endLine":30});
    TEST_SINK.with(|sink| sink.replace(Some(Vec::new())));
    let response = crate::commands::read::handle_read(
        &direct_request(
            "read",
            "reader-sample-read",
            json!({"file":path,"start_line":1,"end_line":30}),
        ),
        &ctx,
    );
    assert!(response.success, "read failed: {response:?}");
    let publications = publications();
    TEST_SINK.with(|sink| sink.replace(None));
    assert!(
        publications.is_empty(),
        "read unexpectedly published a display write"
    );
    drop(dir);
    RecordedCase::new(name, "read", input, publications)
}

fn assert_case_shapes(cases: &[RecordedCase]) {
    for case in cases {
        let kinds: Vec<String> = case
            .writes
            .iter()
            .map(|write| format!("{:?}", write.kind))
            .collect();
        match case.name {
            "bash-running" => assert_eq!(kinds, ["Record"]),
            "read-30-lines" => assert!(kinds.is_empty()),
            "bash-finished" | "bash-failed" | "bash-stopped" => {
                assert_eq!(kinds, ["Record", "Detail", "Completion"])
            }
            _ => assert_eq!(kinds, ["Record", "Detail"]),
        }
        if !case.writes.is_empty() {
            assert_eq!(
                case.body(DisplayKind::Record).unwrap()["outcome"],
                "success",
                "{}: unexpected record",
                case.name
            );
        }
        assert_hashline_shape(case);
    }
    assert_eq!(
        cases
            .iter()
            .find(|case| case.name == "bash-failed")
            .unwrap()
            .body(DisplayKind::Completion)
            .unwrap()["exitCode"],
        23
    );
}

fn assert_hashline_shape(case: &RecordedCase) {
    let (counts, files) = match case.name {
        "edit-hashline-move" => (
            (1, 0, 0, 1),
            json!([{"path":"after.txt","oldPath":"before.txt","change":"moved"}]),
        ),
        "edit-hashline-put" => (
            (1, 1, 0, 0),
            json!([{"path":"before.txt","change":"modified"}]),
        ),
        "edit-hashline-patch" => (
            (2, 1, 1, 0),
            json!([
                {"path":"before.txt","change":"deleted"},
                {"path":"other.txt","change":"modified"},
            ]),
        ),
        _ => return,
    };
    let record = case.body(DisplayKind::Record).unwrap();
    for (field, count) in [
        ("fileCount", counts.0),
        ("modifiedCount", counts.1),
        ("deletedCount", counts.2),
        ("movedCount", counts.3),
    ] {
        assert_eq!(record[field], count, "{}: {record}", case.name);
    }
    if counts.0 == 1 {
        assert_eq!(record["path"], files[0]["path"], "{}: {record}", case.name);
    }
    assert_eq!(
        case.body(DisplayKind::Detail).unwrap()["files"],
        files,
        "{}",
        case.name
    );
}

struct NoticeSample {
    name: &'static str,
    bytes: Vec<u8>,
    view: String,
    input: Value,
}

fn notice_sample(
    name: &'static str,
    record: crate::subc::rich_ui::notices::PullRecord,
) -> NoticeSample {
    let write: cortexkit_role_tool_display::NoticeWrite =
        serde_json::from_slice(&record.bytes).expect("canonical notice record");
    let writer = Principal::Reserved {
        module_id: "aft".into(),
    };
    let joined = cortexkit_role_tool_display::NoticeRecord::from_body(&writer, write.body)
        .expect("notice record joins its writer and view");
    NoticeSample {
        name,
        bytes: record.bytes,
        view: joined.view,
        input: Value::Object(joined.data),
    }
}

fn assert_bash_fallback(pin: &str, case: &RecordedCase, page: &Tree) {
    let (stdout, stderr) = match case.name {
        "bash-finished" => (
            "synthetic background success\n",
            "synthetic success stderr\n",
        ),
        "bash-failed" => ("synthetic background failure", "synthetic failure stderr\n"),
        "bash-stopped" => (
            "synthetic output before stop\n",
            "synthetic stderr before stop\n",
        ),
        "bash-running" => return,
        _ => panic!("{}: missing expected Bash streams", case.name),
    };
    let detail = case.body(DisplayKind::Detail).unwrap();
    assert_eq!(detail["stdout"], stdout, "{}: {detail}", case.name);
    assert_eq!(detail["stderr"], stderr, "{}: {detail}", case.name);

    let expected = format!("{}\n{stderr}", stdout.trim_end_matches('\n'));
    let Some(TreeNode::Component { name, children, .. }) = page.blocks.last() else {
        panic!("{pin}:{}: expected ShellOutput: {page:?}", case.name);
    };
    assert_eq!(name.as_str(), "ShellOutput");
    assert!(
        children.iter().any(|node| matches!(node,
            TreeNode::Component { name, props, .. } if name.as_str() == "CodeBlock"
                && props.iter().any(|(key, value)| key.as_str() == "codeString"
                    && matches!(value, TreeValue::String(text) if text.as_str() == expected))
        )),
        "{pin}:{}: ShellOutput did not draw both detail streams: {page:?}",
        case.name
    );
}

fn evaluate_all(cases: &[RecordedCase], notices: &[NoticeSample]) -> usize {
    let mut evaluations = 0;
    for (pin, _) in crate::subc::tool_views::bus_snapshot()
        .iter()
        .filter(|(pin, _)| !pin.starts_with("nv1:"))
    {
        let manifest = view(pin).expect("served tool view");
        let tool = manifest.tool.as_ref().expect("tool view metadata");
        let selected: Vec<_> = cases
            .iter()
            .filter(|case| match tool.name.as_str() {
                "edit" => {
                    case.tool == "edit"
                        && (tool.input_schema["properties"].get("patch").is_some()
                            == case.input.get("patch").is_some())
                }
                "patch" => case.tool == "apply_patch",
                name => case.tool == name,
            })
            .collect();
        assert!(
            !selected.is_empty(),
            "{pin}: no recorded case for evaluation"
        );
        for case in selected {
            let sample = case.sample();
            for (slot, profile) in [("row", Profile::ToolRow), ("page", Profile::ToolPage)] {
                assert_eq!(
                    manifest.template[slot]["catalog"]["digest"],
                    json!(CATALOG),
                    "{pin}: unexpected catalog"
                );
                let tree = checker::evaluate(
                    &format!("{pin}:{}:{slot}", case.name),
                    &manifest.template[slot],
                    &manifest.record_schema,
                    &tool.input_schema,
                    &sample,
                    profile,
                );
                if case.tool == "bash" && profile == Profile::ToolPage {
                    assert_bash_fallback(pin, case, &tree);
                }
                evaluations += 1;
            }
        }
    }
    let notice_schema =
        cortexkit_role_tool_display::RecordSchema::new("aft/notice/1", 1, BTreeMap::new());
    for pin in notice_view_pins() {
        let manifest = crate::subc::rich_ui::notices::view(pin).expect("served notice view");
        for notice in notices {
            let sample = json!({"input":notice.input});
            for (slot, profile) in [("row", Profile::ToolRow), ("page", Profile::ToolPage)] {
                let document = match slot {
                    "row" => &manifest.template.row,
                    "page" => &manifest.template.page,
                    _ => unreachable!(),
                };
                assert_eq!(document["catalog"]["digest"], json!(CATALOG));
                checker::evaluate(
                    &format!("{pin}:{}:{slot}", notice.name),
                    document,
                    &notice_schema,
                    &manifest.notice.data_schema,
                    &sample,
                    profile,
                );
                evaluations += 1;
            }
        }
    }
    evaluations
}

fn output_dir() -> PathBuf {
    Path::new(crate::test_support::manifest_dir())
        .join("../../.cortexkit/internal-docs/ledgers/tool-views/aft-provider-views-91c70fc8-v3")
}

fn view_filename(pin: &str) -> String {
    format!("{}.json", pin.replace(':', "_"))
}

fn write_json(path: &Path, value: &Value) {
    let mut bytes = serde_json::to_vec_pretty(value).unwrap();
    bytes.push(b'\n');
    std::fs::write(path, bytes).unwrap();
}

fn readme(case_count: usize, view_count: usize, evaluations: usize) -> String {
    format!(
        "# AFT provider views for Occipital and the apps\n\n\
         AFT source: PR #1978 at commit `{COMMIT}`. The shared Occipital catalog digest is\n\
         `{CATALOG}`.\n\n\
         ## Changes since v2\n\n\
         Hashline edit pins now serve Hashline-specific row and page templates. The\n\
         move record reports `movedCount: 1` and the destination path; its detail\n\
         frame carries both the source and destination paths. The plain PUT and\n\
         two-file Hashline patch are new cases.\n\n\
         When Shells is unavailable and there is no separate reader `view.output`,\n\
         the Bash page draws retained stdout and stderr from the display detail.\n\
         The recorder evaluates the terminal Bash pages with those projections\n\
         absent and checks that the rendered code block contains both streams.\n\n\
         ## Recording\n\n\
         Run `{TEST_NAME}` explicitly:\n\n\
         ```sh\n\
         cargo test -p aft-subc --lib record_aft_provider_views_v3 -- --ignored --test-threads=1 --nocapture\n\
         ```\n\n\
         The test invokes AFT's native bash, edit, hashline-edit, write, read and\n\
         apply-patch handlers. It uses the same display lifecycle entry points as the\n\
         `rich_ui` display tests and passes their publications through the production\n\
         `Outbox`, so each saved frame is the canonical `display.write` request AFT\n\
         sends. Background notice bytes come from the real completion queue and the\n\
         production notice recorder. JSON display and notice bodies are never written\n\
         by hand. All project roots are temporary and all file contents are synthetic.\n\n\
         The recorder calls `tool.catalog` through AFT's Occipital management route\n\
         and the real `tool.views` answer handler for all {view_count} served pins. It\n\
         runs {evaluations} evaluations through occipital-lang 0.1.19's\n\
         `evaluate_template`: `ToolRow` and `ToolPage` for tools, with notice context\n\
         enabled for notices. Every record and completion is checked against the\n\
         record schema of the pin named in the frame. A mismatch fails with the\n\
         offending body and schema; no field is removed to make a sample fit.\n\n\
         ## Layout\n\n\
         - `tool-catalog/default.json`: the full reply for Chat Views' unparameterized\n\
           `tool.catalog` read. `head.json`, `worker.json` and `reader.json` capture\n\
           the same operation with the corresponding explicit `preset` argument.\n\
           All four retain AFT's `generation` and `catalog_digest`.\n\
         - `tool-views/`: one one-pin `tool.views` answer per served legacy, versioned\n\
           and `nv1:aft:*` pin. Colons in pins become underscores in filenames.\n\
         - `calls/<case>/input.json`: the tool-call input. `001-*.json`, `002-*.json`,\n\
           etc. are every display request in emission order, named by kind.\n\
         - `notices/bash-finished.json` and `notices/bash-failed.json`: the canonical\n\
           notice records for real background completions.\n\
         - `SHA256SUMS`: sorted SHA-256 hashes of every other file, with paths relative\n\
           to this directory. The recorder prints the manifest's own SHA-256.\n\
           Timings and task IDs may vary on subsequent recordings.\n\n\
         The {case_count} call cases are `bash-finished`, `bash-failed`, `bash-running`\n\
         (captured after output starts but before completion; live bytes are not sent\n\
         in a `display.write`), `bash-stopped` (stopped by a person), `edit`\n\
         (one `edits[]` replacement), `edit-hashline-move`, `edit-hashline-put`,\n\
         `edit-hashline-patch` (two files), `write` (new file),\n\
         `read-30-lines`, and `apply-patch` (two files). Read has no display view and\n\
         AFT emits no `display.write` for it, so that case intentionally contains only\n\
         its input.\n"
    )
}

fn checksum_files(root: &Path, directory: &Path, files: &mut Vec<String>) {
    let mut entries: Vec<_> = std::fs::read_dir(directory)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .collect();
    entries.sort();
    for path in entries {
        if path.is_dir() {
            checksum_files(root, &path, files);
        } else {
            files.push(
                path.strip_prefix(root)
                    .unwrap()
                    .to_str()
                    .unwrap()
                    .replace('\\', "/"),
            );
        }
    }
}

fn write_sample_set(
    root: &Path,
    views: &[(String, Vec<u8>)],
    catalogs: &[(&str, Vec<u8>)],
    cases: &[RecordedCase],
    notices: &[NoticeSample],
    evaluations: usize,
) -> String {
    if root.exists() {
        std::fs::remove_dir_all(root).unwrap();
    }
    std::fs::create_dir_all(root.join("tool-views")).unwrap();
    for (pin, reply) in views {
        std::fs::write(root.join("tool-views").join(view_filename(pin)), reply).unwrap();
    }
    std::fs::create_dir_all(root.join("tool-catalog")).unwrap();
    for (name, reply) in catalogs {
        std::fs::write(
            root.join("tool-catalog").join(format!("{name}.json")),
            reply,
        )
        .unwrap();
    }
    for case in cases {
        let directory = root.join("calls").join(case.name);
        std::fs::create_dir_all(&directory).unwrap();
        write_json(&directory.join("input.json"), &case.input);
        for (index, write) in case.writes.iter().enumerate() {
            let kind = format!("{:?}", write.kind).to_lowercase();
            std::fs::write(
                directory.join(format!("{:03}-{kind}.json", index + 1)),
                &write.frame,
            )
            .unwrap();
        }
    }
    std::fs::create_dir_all(root.join("notices")).unwrap();
    for notice in notices {
        std::fs::write(
            root.join("notices").join(format!("{}.json", notice.name)),
            &notice.bytes,
        )
        .unwrap();
    }
    std::fs::write(
        root.join("README.md"),
        readme(cases.len(), views.len(), evaluations),
    )
    .unwrap();
    let mut files = Vec::new();
    checksum_files(root, root, &mut files);
    files.sort();
    let sums = files
        .into_iter()
        .map(|path| {
            format!(
                "{:x}  {path}\n",
                Sha256::digest(std::fs::read(root.join(&path)).unwrap())
            )
        })
        .collect::<String>();
    std::fs::write(root.join("SHA256SUMS"), &sums).unwrap();
    format!("{:x}", Sha256::digest(sums.as_bytes()))
}

#[test]
#[ignore = "records the Occipital provider-view sample set from native handlers"]
fn record_aft_provider_views_v3() {
    assert_eq!(current::CATALOG_DIGEST, CATALOG);
    let (finished, finished_notice) = background_case(
        "bash-finished",
        "printf 'synthetic background success\\n'; printf 'synthetic success stderr\\n' >&2",
        "Finish a synthetic background command successfully",
    );
    let (failed, failed_notice) = background_case(
        "bash-failed",
        "printf 'synthetic background failure'; printf 'synthetic failure stderr\\n' >&2; exit 23",
        "Finish a synthetic background command with exit 23",
    );
    let notices = vec![
        notice_sample("bash-finished", finished_notice),
        notice_sample("bash-failed", failed_notice),
    ];
    assert!(notices
        .iter()
        .all(|notice| notice.view == "nv1:aft:bash_finished:1"));
    let cases = vec![
        finished,
        failed,
        running_case(),
        stopped_case(),
        file_case(
            "edit",
            "edit",
            json!({"path":"src/example.txt","edits":[{"oldString":"old synthetic text","newString":"new synthetic text"}]}),
            &[("src/example.txt", "old synthetic text\n")],
        ),
        hashline_case(
            "edit-hashline-move",
            &[(
                "before.txt",
                "first synthetic line\nsecond synthetic line\n",
                "MV after.txt",
            )],
        ),
        hashline_case(
            "edit-hashline-put",
            &[(
                "before.txt",
                "old synthetic line\n",
                "PUT 1:\n+new synthetic line",
            )],
        ),
        hashline_case(
            "edit-hashline-patch",
            &[
                ("before.txt", "synthetic file to remove\n", "REM"),
                (
                    "other.txt",
                    "first synthetic line\nsecond synthetic line\n",
                    "CUT 1",
                ),
            ],
        ),
        file_case(
            "write",
            "write",
            json!({"path":"src/new.txt","content":"new synthetic file\nsecond synthetic line\n"}),
            &[],
        ),
        read_case(),
        file_case(
            "apply-patch",
            "apply_patch",
            json!({"patchText":"*** Begin Patch\n*** Update File: src/first.txt\n@@\n-first old\n+first new\n*** Update File: src/second.txt\n@@\n-second old\n+second new\n*** End Patch"}),
            &[
                ("src/first.txt", "first old\n"),
                ("src/second.txt", "second old\n"),
            ],
        ),
    ];
    assert_case_shapes(&cases);
    let evaluations = evaluate_all(&cases, &notices);

    let views = crate::subc::tool_views::bus_snapshot();
    for (pin, bytes) in views {
        let reply: Value = serde_json::from_slice(bytes).expect("canonical tool.views answer");
        if let Some(manifest) = view(pin) {
            assert_eq!(reply["views"][pin], json!(manifest), "{pin}: answer drift");
        } else {
            let manifest = crate::subc::rich_ui::notices::view(pin).unwrap();
            assert_eq!(reply["views"][pin], json!(manifest), "{pin}: answer drift");
        }
    }
    let catalogs = catalog::record();
    let root = output_dir();
    let sums_sha256 = write_sample_set(&root, views, &catalogs, &cases, &notices, evaluations);
    println!(
        "recorded {} views, {} catalogs, {} cases, {} notices, {evaluations} evaluations in {}",
        views.len(),
        catalogs.len(),
        cases.len(),
        notices.len(),
        root.display()
    );
    println!("SHA256SUMS sha256: {sums_sha256}");
}
