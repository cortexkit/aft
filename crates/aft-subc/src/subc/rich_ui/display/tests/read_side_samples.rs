//! Records the read-side sample set that Desktop, the phone and Occipital
//! replay: real requests through AFT's native handlers, registered under the
//! pins `tool.views` serves, with every display write passed through the
//! production `Outbox`. An ignored test, because it writes a reviewable
//! directory rather than asserting one:
//!
//! ```sh
//! cargo test -p aft-subc --lib record_read_side_samples -- --ignored --test-threads=1 --nocapture
//! ```
use super::*;
use crate::run_tool_call::finish_tool_call_response;
use crate::subc::tool_views::{checker, read_side_pin, view};
use occipital_lang::{Profile, TreeNode, TreeValue};
use sha2::{Digest, Sha256};
use std::path::Path;

#[path = "read_side_samples/cases.rs"]
mod cases;
#[path = "read_side_samples/file_pages.rs"]
mod file_pages;
#[path = "read_side_samples/pictures.rs"]
mod pictures;

#[path = "read_side_samples/whole_output.rs"]
mod whole_output;

const SET: &str = "aft-provider-views-read-side-v1";

/// One recorded call and the row it must draw.
struct Recorded {
    name: &'static str,
    tool: &'static str,
    input: Value,
    reply: String,
    is_error: bool,
    frames: Vec<(DisplayKind, Vec<u8>)>,
    bodies: Vec<(DisplayKind, Value)>,
    expect: Expect,
    pictures: Vec<pictures::Attachment>,
}

#[derive(Clone, Copy)]
struct Expect {
    title: &'static str,
    second: Option<&'static str>,
    ended: Option<&'static str>,
}

const fn row(title: &'static str, second: Option<&'static str>, ended: &'static str) -> Expect {
    Expect {
        title,
        second,
        ended: Some(ended),
    }
}

/// The project every case runs in, with one context for all its calls.
struct Project {
    dir: tempfile::TempDir,
    root: aft_engine::path_identity::ProjectRootId,
    ctx: Arc<crate::context::AppContext>,
}

impl Project {
    fn new() -> Self {
        Self::with_files(|_| {})
    }

    fn with_files(setup: impl FnOnce(&Path)) -> Self {
        let (dir, root) = crate::subc::test_support::test_root("read-side-samples");
        let path = root.as_path().to_path_buf();
        let ctx = crate::subc::test_support::inspect_context(&path);
        ctx.update_config(|config| {
            config.storage_dir = Some(path.join("storage"));
            config.experimental_bash_background = true;
            config.github.read = true;
            config.indexes.trigram = true;
            config.indexes.semantic = false;
        });
        let source = ["fn publish() {}", "fn emit() {}", "fn retire() {}"]
            .into_iter()
            .map(str::to_owned)
            .chain((4..=40).map(|line| format!("// synthetic line {line}")))
            .collect::<Vec<_>>()
            .join("\n");
        std::fs::create_dir_all(path.join("src")).unwrap();
        std::fs::write(path.join("src/display.rs"), source + "\n").unwrap();
        std::fs::write(path.join("src/notes.txt"), "synthetic notes\n").unwrap();
        std::fs::create_dir_all(path.join("docs")).unwrap();
        image::RgbImage::from_pixel(4, 3, image::Rgb([17, 47, 71]))
            .save(path.join("docs/shot.png"))
            .unwrap();
        setup(&path);
        aft_engine::test_bridge::display_data::surfaces::serve_text_index_for_test(&ctx);
        Self { dir, root, ctx }
    }

    fn path(&self) -> &Path {
        self.root.as_path()
    }

    fn route(&self, session: &str) -> crate::subc::RouteIdentity {
        let mut route = crate::subc::test_support::route_identity(&self.root, session);
        let data = Arc::get_mut(&mut route.0).unwrap();
        data.role = crate::subc::tool_provider::RouteRole::ToolProviderV1;
        if let crate::sandbox_spawn::AuthenticatedPrincipal::RouteBind { principal_id, .. } =
            &mut data.spawn_principal
        {
            *principal_id = Some("reserved:broca".into());
        }
        route
    }

    /// Runs one agent call: registers it under the served pin, translates the
    /// agent's arguments, runs the native handler and settles the display.
    fn call(
        &self,
        name: &'static str,
        tool: &'static str,
        input: Value,
        expect: Expect,
    ) -> Recorded {
        self.call_in(&format!("read-side-{name}"), name, tool, input, expect)
    }

    /// Registers a call under the pin `tool.views` serves for its tool, with no
    /// test resolver: the production admission path.
    fn admit(
        &self,
        session: &str,
        name: &str,
        tool: &str,
        input: &Value,
    ) -> crate::db::call_ledger::Key {
        let route = self.route(session);
        let pin = read_side_pin(tool).unwrap_or_else(|| panic!("no served view for {tool}"));
        let mut call = subc_protocol::tool_call::ToolCallRequest::new(tool, input.clone());
        call.call_key = Some(name.into());
        call.schema_pin = Some(pin.clone());
        let key = crate::subc::tool_provider::LedgerEdge::key(&route, name);
        TEST_SINK.with(|sink| sink.replace(Some(Vec::new())));
        let before = counters::value_for_test(Registered);
        register(&key, &route, &call);
        assert!(
            counters::value_for_test(Registered) > before,
            "{name}: not admitted"
        );
        key
    }

    fn finish(
        &self,
        name: &'static str,
        tool: &'static str,
        input: Value,
        response: crate::protocol::Response,
        expect: Expect,
    ) -> Recorded {
        let format = crate::subc_format::FormatContext::from_tool_call(tool, &input, self.path());
        let is_error = !response.success;
        let result = finish_tool_call_response(tool, &format, response, false, None, None);
        let publications = TEST_SINK.with(|sink| sink.replace(None)).unwrap();
        let root = self.path().to_string_lossy().into_owned();
        let reply = result.text.replace(&root, "<fixture-root>");
        let mut recorded = Recorded::new(name, tool, input, reply, is_error, publications, expect);
        if tool == "read" {
            recorded.pictures = pictures::attachments(&result.response.data);
        }
        recorded
    }

    fn call_in(
        &self,
        session: &str,
        name: &'static str,
        tool: &'static str,
        input: Value,
        expect: Expect,
    ) -> Recorded {
        let key = self.admit(session, name, tool, &input);
        let translated = match aft_tools::subc_translate::subc_translate(tool, &input, self.path())
        {
            Ok(translated) => Ok(translated),
            // The agent gets the translation error as the call's reply.
            Err(error) => Err(crate::protocol::Response::error(
                name,
                error.code,
                error.message,
            )),
        };
        let principal = self.route(session).spawn_principal.clone();
        let response = {
            let _active = enter(Some(&key));
            let response = match translated {
                Ok(translated) => {
                    let mut params = translated.args;
                    params.insert("id".into(), json!(name));
                    params.insert("command".into(), json!(translated.command));
                    params.insert("session_id".into(), json!(session));
                    let request: crate::protocol::RawRequest =
                        serde_json::from_value(Value::Object(params)).unwrap();
                    crate::sandbox_spawn::with_authenticated_principal(principal, || {
                        native(&request, &self.ctx)
                    })
                }
                Err(response) => response,
            };
            handler_ready(Some(&key), &response);
            response
        };
        reply(
            &key,
            false,
            !response.success,
            response.data["code"].as_str(),
        );
        self.finish(name, tool, input, response, expect)
    }

    /// A call the person declines when asked to allow a read outside the
    /// project. The handler never runs; the reply is the consent layer's
    /// refusal, and the display goes from held to a refused completion.
    fn declined(
        &self,
        name: &'static str,
        tool: &'static str,
        input: Value,
        target: &str,
        expect: Expect,
    ) -> Recorded {
        let key = self.admit(&format!("read-side-{name}"), name, tool, &input);
        reply(&key, true, false, None);
        consent_denied(&key);
        let response = crate::protocol::Response::error(
            name,
            "access_declined",
            format!("Permission to read {target} was declined."),
        );
        reply(&key, false, true, Some("access_declined"));
        self.finish(name, tool, input, response, expect)
    }
}

/// The native handler for a translated request.
fn native(
    request: &crate::protocol::RawRequest,
    ctx: &Arc<crate::context::AppContext>,
) -> crate::protocol::Response {
    use crate::commands;
    match request.command.as_str() {
        "read" => commands::read::handle_read(request, ctx),
        "grep" => commands::grep::handle_grep(request, ctx),
        "glob" => commands::glob::handle_glob(request, ctx),
        "semantic_search" => commands::semantic_search::handle_semantic_search(request, ctx),
        "outline" => commands::outline::handle_outline(request, ctx),
        "zoom" => commands::zoom::handle_zoom(request, ctx),
        "bash_status" => commands::bash_status::handle(request, ctx),
        "bash_kill" => commands::bash_kill::handle(request, ctx),
        "bash_watch" => watch(request, ctx),
        other => panic!("no native handler for {other}"),
    }
}

fn watch(
    request: &crate::protocol::RawRequest,
    ctx: &Arc<crate::context::AppContext>,
) -> crate::protocol::Response {
    use crate::response_finalize::DispatchOutcome;
    let wake = crate::pending_response::DeferredResponseWake::default();
    let outcome = {
        let _wake = wake.install();
        crate::commands::bash_watch::handle_deferred_yieldable(
            request,
            Arc::clone(ctx),
            crate::blocking_wait::ReplyBudget::from(Instant::now()),
            false,
            None,
            None,
        )
    };
    match outcome {
        DispatchOutcome::Immediate(response) => response,
        DispatchOutcome::Deferred(mut pending) => {
            let deadline = Instant::now() + Duration::from_secs(30);
            loop {
                if let Some(response) = (pending.poll)(ctx) {
                    return response;
                }
                assert!(Instant::now() < deadline, "watch did not reply");
                std::thread::sleep(Duration::from_millis(20));
            }
        }
    }
}

impl Recorded {
    fn new(
        name: &'static str,
        tool: &'static str,
        input: Value,
        reply: String,
        is_error: bool,
        publications: Vec<Publication>,
        expect: Expect,
    ) -> Self {
        let mut outbox = Outbox::new();
        let now = Instant::now();
        let mut frames = Vec::new();
        let mut bodies = Vec::new();
        for publication in publications
            .into_iter()
            .filter(|p| p.identity.call_key == name)
        {
            assert!(
                outbox.admit(
                    publication.identity.clone(),
                    publication.kind.clone(),
                    publication.body.clone(),
                    &outbox::ceilings(),
                    now,
                ),
                "{name}: the production outbox refused {:?}",
                publication.kind
            );
            let entry = outbox.pop_due(now).expect("admitted write is due");
            frames.push((publication.kind.clone(), entry.frame));
            bodies.push((publication.kind, publication.body));
        }
        assert!(!bodies.is_empty(), "{name}: no display write");
        Self {
            name,
            tool,
            input,
            reply,
            is_error,
            frames,
            bodies,
            expect,
            pictures: Vec::new(),
        }
    }

    fn body(&self, kind: DisplayKind) -> Value {
        self.bodies
            .iter()
            .find(|(written, _)| *written == kind)
            .map_or(Value::Null, |(_, body)| body.clone())
    }

    fn sample(&self) -> Value {
        json!({
            "input": self.input,
            "record": self.body(DisplayKind::Record),
            "completion": self.body(DisplayKind::Completion),
            "detail": self.body(DisplayKind::Detail),
            "output": self.reply,
            "isError": self.is_error,
        })
    }
}

fn string_prop<'a>(
    props: &'a [(occipital_lang::DisplayText, TreeValue)],
    key: &str,
) -> Option<&'a str> {
    props.iter().find_map(|(name, value)| match value {
        TreeValue::String(value) if name.as_str() == key => Some(value.as_str()),
        _ => None,
    })
}

/// Evaluates both templates, checks the row words and, for picture samples,
/// checks the page against the media retained for the call.
fn check(case: &Recorded, problems: &mut Vec<String>, media: Option<&Value>) -> usize {
    let pin = read_side_pin(case.tool).unwrap();
    let manifest = view(pin).unwrap();
    let tool = manifest.tool.as_ref().unwrap();
    for (kind, body) in &case.bodies {
        let map = body.as_object().unwrap();
        let valid = match kind {
            DisplayKind::Record => validate_record(map, &manifest.record_schema),
            DisplayKind::Completion => validate_completion(map, &manifest.record_schema),
            _ => cortexkit_role_tool_display::schema::validate_detail(map),
        };
        valid.unwrap_or_else(|error| panic!("{}: {kind:?} {body}: {error:?}", case.name));
    }
    let mut sample = case.sample();
    if let Some(media) = media {
        sample["media"] = media.clone();
    }
    let mut evaluations = 0;
    for (slot, profile) in [("row", Profile::ToolRow), ("page", Profile::ToolPage)] {
        let tree = checker::evaluate(
            &format!("{pin}:{}:{slot}", case.name),
            &manifest.template[slot],
            &manifest.record_schema,
            &tool.input_schema,
            &sample,
            profile,
        );
        evaluations += 1;
        if profile != Profile::ToolRow {
            if let Some(media) = media {
                let ids: Vec<_> = media
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|item| item["id"].as_str().unwrap())
                    .collect();
                checker::read_side::assert_picture_page(&tree, &ids, &case.reply);
            }
            continue;
        }
        let TreeNode::Component {
            props, children, ..
        } = checker::read_side::row_header(&tree)
        else {
            panic!("{}: expected one tool header: {:?}", case.name, tree.blocks);
        };
        let ended = children.iter().find_map(|slot| match slot {
            TreeNode::Component { children, .. } => children.iter().find_map(|node| match node {
                TreeNode::Component { props, .. } => string_prop(props, "text"),
                _ => None,
            }),
            _ => None,
        });
        let record = case.body(DisplayKind::Record);
        let drew = (
            string_prop(props, "title"),
            string_prop(props, "subtitle"),
            ended,
        );
        let expected = (
            Some(case.expect.title),
            case.expect.second,
            case.expect.ended,
        );
        if drew != expected {
            problems.push(format!(
                "{}: drew {drew:?}, expected {expected:?}; record {record}; reply {:?}",
                case.name, case.reply
            ));
        }
    }
    evaluations
}

fn write_json(path: &Path, value: &Value) {
    let mut bytes = serde_json::to_vec_pretty(value).unwrap();
    bytes.push(b'\n');
    std::fs::write(path, bytes).unwrap();
}

fn write_call(directory: &Path, case: &Recorded) {
    std::fs::create_dir_all(directory).unwrap();
    write_json(&directory.join("input.json"), &case.input);
    std::fs::write(directory.join("reply.txt"), &case.reply).unwrap();
    write_json(
        &directory.join("case.json"),
        &json!({"tool":case.tool,"isError":case.is_error,"title":case.expect.title,
            "second":case.expect.second,"ended":case.expect.ended}),
    );
    for (index, (kind, frame)) in case.frames.iter().enumerate() {
        let kind = format!("{kind:?}").to_lowercase();
        std::fs::write(
            directory.join(format!("{:03}-{kind}.json", index + 1)),
            frame,
        )
        .unwrap();
    }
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

fn write_set(root: &Path, cases: &[Recorded], evaluations: usize) -> String {
    if root.exists() {
        std::fs::remove_dir_all(root).unwrap();
    }
    std::fs::create_dir_all(root.join("tool-views")).unwrap();
    let snapshot = crate::subc::tool_views::bus_snapshot();
    let mut views = 0;
    for (pin, reply) in snapshot
        .iter()
        .filter(|(pin, _)| crate::subc::tool_views::is_read_side_pin(pin))
    {
        std::fs::write(
            root.join("tool-views")
                .join(format!("{}.json", pin.replace(':', "_"))),
            reply,
        )
        .unwrap();
        views += 1;
    }
    for case in cases {
        write_call(&root.join("calls").join(case.name), case);
    }
    std::fs::write(
        root.join("README.md"),
        cases::readme(cases, views, evaluations),
    )
    .unwrap();
    write_sums(root)
}

fn write_sums(root: &Path) -> String {
    let mut files = Vec::new();
    checksum_files(root, root, &mut files);
    files.sort();
    let sums: String = files
        .into_iter()
        .map(|path| {
            format!(
                "{:x}  {path}\n",
                Sha256::digest(std::fs::read(root.join(&path)).unwrap())
            )
        })
        .collect();
    std::fs::write(root.join("SHA256SUMS"), &sums).unwrap();
    format!("{:x}", Sha256::digest(sums.as_bytes()))
}

#[test]
#[ignore = "records the read-side sample set from native handlers"]
fn record_read_side_samples() {
    let project = Project::new();
    let cases = cases::record(&project);
    let mut problems = Vec::new();
    let evaluations: usize = cases
        .iter()
        .map(|case| check(case, &mut problems, None))
        .sum();
    assert!(problems.is_empty(), "{}", problems.join("\n"));
    // The build server mounts tracked fixtures read-only; write elsewhere there.
    let root = std::env::var_os("AFT_READ_SIDE_SAMPLES_OUT")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| {
            Path::new(crate::test_support::manifest_dir())
                .join("../aft/tests/fixtures/tool_views")
                .join(SET)
        });
    let sums = write_set(&root, &cases, evaluations);
    println!(
        "recorded {} cases, {evaluations} evaluations in {}",
        cases.len(),
        root.display()
    );
    println!("SHA256SUMS sha256: {sums}");
    drop(project.dir);
}
