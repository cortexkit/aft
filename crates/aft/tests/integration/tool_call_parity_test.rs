use std::fs;
use std::path::Path;
use std::thread;
use std::time::{Duration, Instant};

use aft::protocol::Response;
use aft::subc_format::{format_response_with_context, FormatContext};
use aft::subc_translate::{subc_translate_with_context, TranslateContext};
use serde_json::{json, Map, Value};

use super::helpers::AftProcess;

const SESSION_ID: &str = "tool-call-parity-session";
// A clear probe must persist, but each compared reply must also be clear: an
// idle maintenance drain can start after the last probe, even without OS events.
const WATCHER_QUIET_WINDOW: Duration = Duration::from_millis(250);

fn parity_project() -> tempfile::TempDir {
    // Release-profile tools skip OS-temp undo snapshots, while the conflicts
    // case must not discover this checkout as an ancestor Git repository.
    let home = std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .expect("parity fixture home directory");
    let scratch = std::path::PathBuf::from(home).join(".cache/aft-parity-projects");
    fs::create_dir_all(&scratch).expect("create parity scratch root");
    let project = tempfile::Builder::new()
        .prefix("project-")
        .tempdir_in(scratch)
        .expect("create parity project");
    fs::write(project.path().join("Makefile"), "").expect("declare fixture project");
    project
}

struct ParityCase {
    label: &'static str,
    tool: &'static str,
    arguments: Value,
}

#[derive(Clone, Copy)]
enum GlobMtimeProfile {
    Distinct,
    Equal,
}

impl GlobMtimeProfile {
    fn expected_text(self) -> &'static str {
        match self {
            Self::Distinct => {
                "5 files matching **/*.txt\n\nsrc/read.txt\nsrc/edit_ambiguous.txt\nsrc/search.txt\nsrc/edit.txt\nsrc/patch.txt"
            }
            Self::Equal => {
                "5 files matching **/*.txt\n\nsrc/edit.txt\nsrc/edit_ambiguous.txt\nsrc/patch.txt\nsrc/read.txt\nsrc/search.txt"
            }
        }
    }
}

#[test]
fn tool_call_matches_direct_spine_envelopes() {
    run_tool_call_parity(GlobMtimeProfile::Distinct, parity_cases());
}

#[test]
fn tool_call_glob_matches_direct_spine_with_equal_mtimes() {
    run_tool_call_parity(GlobMtimeProfile::Equal, vec![glob_parity_case()]);
}

fn run_tool_call_parity(glob_mtimes: GlobMtimeProfile, cases: Vec<ParityCase>) {
    let direct_project = parity_project();
    let tool_call_project = parity_project();
    create_fixture_project(direct_project.path(), glob_mtimes);
    create_fixture_project(tool_call_project.path(), glob_mtimes);

    let mut direct_aft = AftProcess::spawn();
    let mut tool_call_aft = AftProcess::spawn();
    configure_project(&mut direct_aft, direct_project.path(), "cfg-direct");
    configure_project(
        &mut tool_call_aft,
        tool_call_project.path(),
        "cfg-tool-call",
    );

    for case in cases {
        let request_id = format!("tool-call-parity-{}", case.label);
        let direct_request = direct_request(
            &request_id,
            case.tool,
            &case.arguments,
            direct_project.path(),
        );
        let tool_call_request = json!({
            "id": request_id,
            "command": "tool_call",
            "session_id": SESSION_ID,
            "name": case.tool,
            "arguments": case.arguments,
        });

        let replay_safe = matches!(
            case.tool,
            "read" | "grep" | "glob" | "search" | "inspect" | "status" | "conflicts" | "zoom"
        ) || (case.tool == "safety" && case.arguments["op"] == "list");
        let direct_response = send_quiescent_parity_request(
            &mut direct_aft,
            direct_project.path(),
            direct_request,
            &format!("{}-direct", case.label),
            replay_safe,
        );
        let mut tool_call_response = send_quiescent_parity_request(
            &mut tool_call_aft,
            tool_call_project.path(),
            tool_call_request,
            &format!("{}-tool-call", case.label),
            replay_safe,
        );
        if case.label == "status_snapshot" {
            assert_lifecycle_census_presence(&direct_response);
            assert_lifecycle_census_presence(&tool_call_response);
        }

        assert_eq!(
            direct_response["success"], tool_call_response["success"],
            "success mismatch for {}: direct={direct_response:#} tool_call={tool_call_response:#}",
            case.label,
        );
        assert_eq!(
            direct_response["success"].as_bool().map(|success| !success),
            tool_call_response["success"]
                .as_bool()
                .map(|success| !success),
            "derived is_error mismatch for {}",
            case.label
        );
        assert_eq!(
            direct_response.get("code"),
            tool_call_response.get("code"),
            "error code mismatch for {}",
            case.label
        );
        if case.label == "edit_ambiguous_match" {
            assert_eq!(direct_response["code"], "ambiguous_match");
            let message = direct_response["message"].as_str().unwrap_or_default();
            assert!(message.contains("occurrence"));
            assert!(message.contains("1-based"));
            assert!(!message.contains("0-based"));
            assert!(!message.contains("0-indexed"));
            let occurrences = direct_response["occurrences"]
                .as_array()
                .expect("ambiguous edit occurrences");
            assert_eq!(occurrences[0]["occurrence"], 1);
            assert_eq!(occurrences[1]["occurrence"], 2);
        }

        let expected_text = formatted_text_from_direct_response(
            case.tool,
            &case.arguments,
            direct_project.path(),
            &direct_response,
        );
        let actual_text = tool_call_response["text"]
            .as_str()
            .unwrap_or_else(|| panic!("tool_call response missing text for {}", case.label));
        let normalized_expected_text = normalize_text(
            &expected_text,
            direct_project.path(),
            direct_aft.cache_dir(),
        );
        let normalized_actual_text = normalize_text(
            actual_text,
            tool_call_project.path(),
            tool_call_aft.cache_dir(),
        );
        assert_eq!(
            normalized_expected_text, normalized_actual_text,
            "formatted text mismatch for {}",
            case.label
        );
        if case.label == "glob_matches" {
            assert_eq!(
                normalized_actual_text.replace('\\', "/"),
                glob_mtimes.expected_text()
            );
        }

        let mut expected_envelope = direct_response;
        expected_envelope
            .as_object_mut()
            .expect("direct response is object")
            .insert("text".to_string(), Value::String(expected_text));

        if case.tool == "status" {
            normalize_status_admission_clocks(&mut expected_envelope);
            normalize_status_admission_clocks(&mut tool_call_response);
        }

        let expected_envelope = normalized_envelope(
            expected_envelope,
            direct_project.path(),
            direct_aft.cache_dir(),
        );
        let actual_envelope = normalized_envelope(
            tool_call_response,
            tool_call_project.path(),
            tool_call_aft.cache_dir(),
        );
        assert_eq!(
            expected_envelope, actual_envelope,
            "full envelope mismatch for {}",
            case.label
        );
    }

    assert!(direct_aft.shutdown().success());
    assert!(tool_call_aft.shutdown().success());
}

#[derive(Clone, Copy)]
enum ParityPoll {
    Readiness,
    Compared,
}

fn send_quiescent_parity_request(
    aft: &mut AftProcess,
    project: &Path,
    request: Value,
    label: &str,
    replay_safe: bool,
) -> Value {
    let readiness_arguments = json!({"pattern": "needle", "path": "src/search.txt"});
    let mut attempt = 0;
    quiescent_parity_response(
        label,
        replay_safe,
        |poll| {
            match poll {
                ParityPoll::Readiness => {
                    attempt += 1;
                    send_json(
                        aft,
                        direct_request(
                            &format!("watcher-readiness-{label}-{attempt}"),
                            "grep",
                            &readiness_arguments,
                            project,
                        ),
                    )
                }
                // Request IDs correlate replies; they are not new mutation attempts.
                // Only read-only operations may be repeated after a pending snapshot.
                ParityPoll::Compared => send_json(aft, request.clone()),
            }
        },
        Instant::now,
        || thread::sleep(Duration::from_millis(10)),
    )
}

fn quiescent_parity_response(
    label: &str,
    replay_safe: bool,
    mut send: impl FnMut(ParityPoll) -> Value,
    mut now: impl FnMut() -> Instant,
    mut pause: impl FnMut(),
) -> Value {
    let deadline = now() + Duration::from_secs(10);
    let mut quiet_since = None;
    let mut last_pending_reply = None;
    loop {
        let readiness = send(ParityPoll::Readiness);
        assert_eq!(
            readiness["success"], true,
            "watcher readiness query failed before {label}: {readiness:#}"
        );
        if watcher_quiet_window_elapsed(
            &mut quiet_since,
            has_pending_watcher_changes(&readiness),
            now(),
        ) {
            let response = send(ParityPoll::Compared);
            // A probe is only a snapshot. Do not compare a later reply that
            // raced with a newly started maintenance drain, or hide its warning.
            if !has_pending_watcher_changes(&response) {
                return response;
            }
            assert!(
                replay_safe,
                "refusing to replay mutating parity request {label}: {response:#}"
            );
            last_pending_reply = Some(response);
            quiet_since = None;
        }
        assert!(
            now() < deadline,
            "timed out waiting for watcher quiescence before {label}: readiness={readiness:#}, last pending reply={last_pending_reply:#?}"
        );
        pause();
    }
}

fn watcher_quiet_window_elapsed(
    quiet_since: &mut Option<Instant>,
    pending: bool,
    now: Instant,
) -> bool {
    if pending {
        *quiet_since = None;
        return false;
    }

    let Some(quiet_since) = quiet_since else {
        *quiet_since = Some(now);
        return false;
    };
    now.duration_since(*quiet_since) >= WATCHER_QUIET_WINDOW
}

fn has_pending_watcher_changes(response: &Value) -> bool {
    response
        .get("gaps")
        .and_then(Value::as_array)
        .is_some_and(|gaps| gaps.iter().any(|gap| gap["kind"] == "watcher_pending"))
}

fn watcher_parity_response(text: &str, pending: bool) -> Value {
    let mut response = Response {
        id: "watcher-parity-fixture".to_string(),
        success: true,
        data: json!({"text": text}),
        notices: Default::default(),
    };
    // Use the production gap attachment and wire serialization, not a second
    // hand-written definition of where a pending watcher gap should appear.
    aft::response_finalize::attach_watcher_query_gap(&mut response, pending);
    serde_json::to_value(response).expect("serialize watcher parity response")
}

#[test]
fn parity_waits_for_actual_reply_after_a_clear_watcher_probe() {
    use std::cell::Cell;
    for route in ["direct", "tool_call"] {
        let start = Instant::now();
        let clock = Cell::new(0_u64);
        let mut compared_at = Vec::new();
        let response = quiescent_parity_response(
            route,
            true,
            |poll| match poll {
                ParityPoll::Readiness => watcher_parity_response("ready", false),
                ParityPoll::Compared => {
                    compared_at.push(clock.get());
                    if compared_at.len() == 1 {
                        watcher_parity_response("late maintenance snapshot", true)
                    } else {
                        watcher_parity_response("quiescent snapshot", false)
                    }
                }
            },
            || start + Duration::from_millis(clock.get()),
            || clock.set(clock.get() + 125),
        );
        assert_eq!(
            response["text"], "quiescent snapshot",
            "{route} must not compare a pending reply"
        );
        assert!(!has_pending_watcher_changes(&response));
        assert_eq!(
            compared_at,
            [250, 625],
            "a late drain must restart the quiet interval for {route}"
        );
    }
}

#[cfg(feature = "test-timing-hooks")]
#[test]
fn parity_waits_for_real_maintenance_drain_between_calls() {
    use aft::context::{default_language_provider_factory, AppContext};
    use aft::executor::{Executor, Lane};
    use aft::path_identity::ProjectRootId;
    use aft::run_tool_call::{run_tool_call, ToolCallContext, ToolCallOutcome};
    use aft::runtime_drain::{
        drain_watcher_events_bounded, install_watcher_phase_commit_gate_for_test,
        WATCHER_PATH_DRAIN_BATCH_CAP,
    };
    use aft::watcher_filter::WatcherDispatchEvent;
    use std::cell::Cell;
    use std::sync::Arc;

    crate::helpers::disable_in_process_file_watcher();
    let project = parity_project();
    let root = project.path().canonicalize().unwrap();
    let storage = tempfile::tempdir().unwrap();
    let path = root.join("todos.rs");
    fs::write(&path, "// TODO: maintenance parity\nfn main() {}\n").unwrap();
    let mut config = aft::config::Config {
        storage_dir: Some(storage.path().to_path_buf()),
        ..aft::config::Config::default()
    };
    config.indexes.trigram = false;
    config.indexes.semantic = false;
    config.indexes.callgraph = false;
    let ctx = Arc::new(
        AppContext::new(
            default_language_provider_factory(),
            crate::context_storage::isolate(config),
        )
        .with_test_checkpoint_store(),
    );
    let configure: aft::protocol::RawRequest = serde_json::from_value(json!({
        "id": "configure-forced-pair", "command": "configure", "harness": "opencode",
        "project_root": root, "storage_dir": storage.path(),
        "config": crate::helpers::user_config(json!({
            "indexes": {"trigram": false, "semantic": false, "callgraph": false},
        }))
    }))
    .unwrap();
    let configured = aft::commands::configure::handle_configure(&configure, &ctx);
    assert!(configured.success, "{configured:?}");
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        aft::runtime_drain::drain_deferred_configure_maintenance(&ctx);
        if !ctx.root_too_broad() && ctx.config().project_root.as_deref() == Some(root.as_path()) {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "fixture configure did not become active"
        );
        thread::sleep(Duration::from_millis(10));
    }
    ctx.isolate_cold_build_limiter_for_test(2);
    ctx.set_harness(aft::harness::Harness::Opencode);
    ctx.set_heavy_root_work_allowed(true);
    assert!(
        ctx.watcher_rx().lock().is_none(),
        "no OS watcher is installed"
    );
    let arguments = json!({"sections": "todos", "scope": ".", "topK": 5});
    let request: aft::protocol::RawRequest =
        serde_json::from_value(direct_request("forced-pair", "inspect", &arguments, &root))
            .unwrap();
    let aft::response_finalize::DispatchOutcome::Deferred(mut pending) =
        aft::commands::inspect::handle_inspect_deferred(&request, ctx.clone())
    else {
        panic!("native inspect should use its deferred producer")
    };
    let deadline = Instant::now() + Duration::from_secs(15);
    let direct = loop {
        if let Some(response) = (pending.poll)(&ctx) {
            break response;
        }
        assert!(Instant::now() < deadline, "direct inspect completion");
        thread::sleep(Duration::from_millis(10));
    };
    assert!(direct.success, "{direct:?}");
    let expected = formatted_text_from_direct_response(
        "inspect",
        &arguments,
        &root,
        &serde_json::to_value(direct).unwrap(),
    );
    assert!(!expected.contains("Watcher changes pending"));
    assert!(!ctx.watcher_query_has_pending_changes());

    let executor = Executor::new();
    let root_id = ProjectRootId::from_path(&root).unwrap();
    executor.register_actor(root_id.clone(), ctx.clone());
    let (events, receiver) = crossbeam_channel::unbounded();
    *ctx.watcher_rx().lock() = Some(receiver);
    let (entered, release) = install_watcher_phase_commit_gate_for_test(path.clone());
    let start = Instant::now();
    let clock = Cell::new(0_u64);
    let mut compared = 0;
    let response = quiescent_parity_response(
        "forced-maintenance",
        true,
        |poll| match poll {
            ParityPoll::Readiness => {
                watcher_parity_response("ready", ctx.watcher_query_has_pending_changes())
            }
            ParityPoll::Compared => {
                compared += 1;
                let maintenance = if compared == 1 {
                    // All readiness probes were clear. Start a real maintenance-lane
                    // drain only between the direct reply and the tool_call reply.
                    events
                        .send(WatcherDispatchEvent::Paths(vec![path.clone()]))
                        .unwrap();
                    let pending = executor.submit_maintenance_async(
                        root_id.clone(),
                        Lane::MaintenanceCommit,
                        "forced-watcher-drain".into(),
                        Box::new(|ctx| {
                            drain_watcher_events_bounded(ctx, WATCHER_PATH_DRAIN_BATCH_CAP);
                            Response {
                                id: "forced-watcher-drain".into(),
                                success: true,
                                data: json!({}),
                                notices: Default::default(),
                            }
                        }),
                    );
                    entered
                        .recv_timeout(Duration::from_secs(30))
                        .expect("maintenance drain reached its application gate");
                    assert!(
                        !ctx.watcher_drain_has_work(),
                        "the receiver is empty and the continuation is owned by the drain"
                    );
                    assert!(
                        ctx.watcher_query_has_pending_changes(),
                        "the real drain is still in flight"
                    );
                    Some(pending)
                } else {
                    None
                };
                let outcome = run_tool_call(
                    "inspect",
                    arguments.clone(),
                    &FormatContext::from_tool_call("inspect", &arguments, &root),
                    &ToolCallContext {
                        request_id: "forced-pair".into(),
                        project_root: root.clone(),
                        standard_edit_grammar: true,
                        ..ToolCallContext::default()
                    },
                    &ctx,
                    &|request, ctx| aft::commands::inspect::handle_inspect(&request, ctx),
                    None,
                    None,
                );
                let ToolCallOutcome::Unary(result) = outcome;
                assert!(result.response.success, "{}", result.text);
                if let Some(maintenance) = maintenance {
                    assert!(
                        result.text.contains("Watcher changes pending"),
                        "a real drain must produce the production trailer"
                    );
                    release.send(()).unwrap();
                    assert!(maintenance.blocking_recv().unwrap().success);
                    let deadline = Instant::now() + Duration::from_secs(15);
                    while ctx.watcher_drain_has_work() {
                        assert!(Instant::now() < deadline, "forced maintenance must finish");
                        drain_watcher_events_bounded(&ctx, WATCHER_PATH_DRAIN_BATCH_CAP);
                    }
                    assert!(!ctx.watcher_query_has_pending_changes());
                }
                let mut wire = serde_json::to_value(result.response).unwrap();
                wire["text"] = Value::String(result.text);
                wire
            }
        },
        || start + Duration::from_millis(clock.get()),
        || clock.set(clock.get() + 125),
    );
    assert_eq!(
        response["text"], expected,
        "formatted text mismatch for inspect_todos after forced maintenance drain"
    );
    assert_eq!(compared, 2, "the pending real reply must not be compared");
}

#[test]
#[should_panic(expected = "timed out waiting for watcher quiescence")]
fn parity_wait_for_watcher_quiescence_has_a_deadline() {
    use std::cell::Cell;
    let start = Instant::now();
    let clock = Cell::new(0_u64);
    quiescent_parity_response(
        "always-busy",
        true,
        |poll| match poll {
            ParityPoll::Readiness => watcher_parity_response("ready", false),
            ParityPoll::Compared => watcher_parity_response("still busy", true),
        },
        || start + Duration::from_secs(clock.get()),
        || clock.set(clock.get() + 1),
    );
}

#[test]
#[should_panic(expected = "refusing to replay mutating parity request")]
fn parity_wait_does_not_replay_mutating_requests() {
    use std::cell::Cell;
    let start = Instant::now();
    let clock = Cell::new(0_u64);
    quiescent_parity_response(
        "write",
        false,
        |poll| match poll {
            ParityPoll::Readiness => watcher_parity_response("ready", false),
            ParityPoll::Compared => watcher_parity_response("must not write twice", true),
        },
        || start + Duration::from_secs(clock.get()),
        || clock.set(clock.get() + 1),
    );
}

#[test]
fn watcher_quiet_window_requires_an_uninterrupted_clear_interval() {
    let start = Instant::now();
    let mut quiet_since = None;

    assert!(!watcher_quiet_window_elapsed(
        &mut quiet_since,
        false,
        start,
    ));
    assert!(!watcher_quiet_window_elapsed(
        &mut quiet_since,
        false,
        start + Duration::from_millis(125),
    ));
    assert!(!watcher_quiet_window_elapsed(
        &mut quiet_since,
        true,
        start + Duration::from_millis(200),
    ));
    assert!(!watcher_quiet_window_elapsed(
        &mut quiet_since,
        false,
        start + Duration::from_millis(201),
    ));
    assert!(!watcher_quiet_window_elapsed(
        &mut quiet_since,
        false,
        start + Duration::from_millis(450),
    ));
    assert!(watcher_quiet_window_elapsed(
        &mut quiet_since,
        false,
        start + Duration::from_millis(451),
    ));
}

#[test]
fn standalone_tool_call_carries_hashline_registration_for_later_sessions() {
    let project = parity_project();
    let root = std::fs::canonicalize(project.path()).expect("canonical project");
    let file = root.join("hashline-carrier.txt");
    fs::write(&file, "alpha\nbeta\n").expect("write hashline carrier fixture");
    let mut aft = AftProcess::spawn();

    let configure = send_json(
        &mut aft,
        json!({
            "id": "hashline-carrier-configure",
            "command": "configure",
            "session_id": "configure-owner",
            "project_root": root,
            "harness": "opencode",
            "edit_slot_survives": true,
            "config": [{
                "tier": "project",
                "source": root.join(".cortexkit/aft.jsonc"),
                "doc": json!({
                    "edit_mode": "hashline",
                    "indexes": { "trigram": false, "semantic": false }
                }).to_string()
            }]
        }),
    );
    assert!(
        configure["success"].as_bool().unwrap_or(false),
        "{configure:#}"
    );

    let read = send_json(
        &mut aft,
        json!({
            "id": "hashline-carrier-read",
            "command": "tool_call",
            "session_id": "later-hashline-session",
            "edit_slot_survives": true,
            "name": "read",
            "arguments": { "path": file }
        }),
    );
    assert!(read["success"].as_bool().unwrap_or(false), "{read:#}");
    assert!(read["hashline_tag"].as_str().is_some(), "{read:#}");
    assert!(read["text"].as_str().unwrap_or_default().starts_with('['));

    let downgraded = send_json(
        &mut aft,
        json!({
            "id": "hashline-carrier-downgrade",
            "command": "tool_call",
            "session_id": "later-default-session",
            "edit_slot_survives": false,
            "name": "edit",
            "arguments": {
                "path": file,
                "edits": [{ "oldString": "alpha", "newString": "omega" }]
            }
        }),
    );
    assert!(
        downgraded["success"].as_bool().unwrap_or(false),
        "{downgraded:#}"
    );
    assert_eq!(downgraded["warnings"][0]["code"], "hashline_downgraded");
    assert!(downgraded["text"]
        .as_str()
        .unwrap_or_default()
        .contains("Hashline mode was downgraded"));

    let repeat = send_json(
        &mut aft,
        json!({
            "id": "hashline-carrier-downgrade-repeat",
            "command": "tool_call",
            "session_id": "later-default-session",
            "edit_slot_survives": false,
            "name": "read",
            "arguments": { "path": file }
        }),
    );
    assert!(repeat["success"].as_bool().unwrap_or(false), "{repeat:#}");
    assert!(repeat.get("warnings").is_none(), "{repeat:#}");

    assert!(aft.shutdown().success());
}

/// One process per edit mode in the project's config: the open project's
/// registration decides, also when the config has changed since it was made and
/// the process was restarted with the new one.
#[test]
fn a_session_follows_the_edit_registration_its_requests_carry() {
    for configured in ["hashline", "default"] {
        let project = parity_project();
        let root = std::fs::canonicalize(project.path()).expect("canonical project");
        let file = root.join("notes.txt");
        fs::write(&file, "alpha\nbeta\n").expect("write fixture");
        let mut aft = AftProcess::spawn();
        let hashline = json!({ "lease": "project-hashline", "format": "hashline" });
        let standard = json!({ "lease": "project-standard", "format": "standard" });

        let configure = send_json(
            &mut aft,
            json!({
                "id": "registration-configure",
                "command": "configure",
                "session_id": "starter",
                "project_root": root,
                "harness": "opencode",
                "edit_registration_per_request": true,
                "config": [{
                    "tier": "project",
                    "source": root.join(".cortexkit/aft.jsonc"),
                    "doc": json!({
                        "edit_mode": configured,
                        "indexes": { "trigram": false, "semantic": false }
                    }).to_string()
                }]
            }),
        );
        assert_eq!(configure["success"], true, "{configure:#}");
        assert!(
            !configure.to_string().contains("hashline_downgraded"),
            "configure cannot know a registration that arrives later: {configure:#}"
        );

        let tool_call = |aft: &mut AftProcess,
                         id: &str,
                         session: &str,
                         registration: Option<&Value>,
                         name: &str,
                         arguments: Value| {
            let mut request = json!({
                "id": id,
                "command": "tool_call",
                "session_id": session,
                "name": name,
                "arguments": arguments,
            });
            if let Some(registration) = registration {
                request["edit_registration"] = registration.clone();
            }
            send_json(aft, request)
        };

        let read = tool_call(
            &mut aft,
            "tagged-read",
            "hashline-session",
            Some(&hashline),
            "read",
            json!({ "path": file }),
        );
        let tag = read["hashline_tag"].as_str().expect("tagged read");
        let preflight = tool_call(
            &mut aft,
            "preflight",
            "hashline-session",
            Some(&hashline),
            "hashline_preflight",
            json!({ "patch": format!("[notes.txt#{tag}]\nPUT 1:\n+omega") }),
        );
        assert_eq!(preflight["success"], true, "{preflight:#}");

        let edit = tool_call(
            &mut aft,
            "standard-edit",
            "standard-session",
            Some(&standard),
            "edit",
            json!({ "path": file, "edits": [{ "oldString": "beta", "newString": "gamma" }] }),
        );
        assert_eq!(edit["success"], true, "{edit:#}");
        assert_eq!(fs::read(&file).unwrap(), b"alpha\ngamma\n");
        assert_eq!(
            edit.to_string().contains("hashline_downgraded"),
            configured == "hashline",
            "{edit:#}"
        );

        // The same live session through both registrations, as a tool call and
        // as a raw shell command.
        let conflicting_read = tool_call(
            &mut aft,
            "conflicting-read",
            "hashline-session",
            Some(&standard),
            "read",
            json!({ "path": file }),
        );
        let conflicting_shell = send_json(
            &mut aft,
            json!({
                "id": "conflicting-shell",
                "command": "bash",
                "session_id": "hashline-session",
                "edit_registration": standard,
                "params": { "command": "cat notes.txt" }
            }),
        );
        for refused in [&conflicting_read, &conflicting_shell] {
            assert_eq!(refused["success"], false, "{refused:#}");
            assert_eq!(refused["code"], "edit_registration_conflict");
            let message = refused["message"].as_str().unwrap_or_default();
            assert!(message.contains("hashline") && message.contains("standard"));
        }

        // Closing the first project frees the session for the other one.
        let released = send_json(
            &mut aft,
            json!({
                "id": "release",
                "command": "release_edit_registration",
                "lease": "project-hashline"
            }),
        );
        assert_eq!(released["released_sessions"], 1, "{released:#}");
        let standard_read = tool_call(
            &mut aft,
            "standard-read",
            "hashline-session",
            Some(&standard),
            "read",
            json!({ "path": file }),
        );
        assert_eq!(standard_read["success"], true, "{standard_read:#}");
        assert!(standard_read.get("hashline_tag").is_none());

        assert!(aft.shutdown().success());
    }
}

#[test]
fn hashline_tool_call_activates_read_edit_undo_and_seamless_default_rebind() {
    let project = parity_project();
    let root = std::fs::canonicalize(project.path()).expect("canonical project");
    let file = root.join("hashline.txt");
    fs::write(&file, "alpha\nbeta\n").expect("write hashline fixture");
    let mut aft = AftProcess::spawn();

    assert!(
        configure_edit_mode(&mut aft, &root, "hashline-configure-on", "hashline")["success"]
            .as_bool()
            .unwrap_or(false)
    );

    let read = send_json(
        &mut aft,
        json!({
            "id": "hashline-read",
            "command": "tool_call",
            "session_id": SESSION_ID,
            "name": "read",
            "arguments": { "filePath": file }
        }),
    );
    assert!(read["success"].as_bool().unwrap_or(false), "{read:#}");
    let tag = read["hashline_tag"]
        .as_str()
        .expect("tool-call read must carry a hashline tag");
    assert!(read["text"].as_str().unwrap_or_default().starts_with('['));

    let patch = format!("*** Begin Patch\n[hashline.txt#{tag}]\nPUT 1:\n+omega\n*** End Patch");
    let edit = send_json(
        &mut aft,
        json!({
            "id": "hashline-edit",
            "command": "tool_call",
            "session_id": SESSION_ID,
            "name": "edit",
            "arguments": { "patch": patch }
        }),
    );
    assert!(edit["success"].as_bool().unwrap_or(false), "{edit:#}");
    assert_eq!(fs::read(&file).unwrap(), b"omega\nbeta\n");
    assert!(edit["op_id"].as_str().is_some());

    let legacy_rejection = send_json(
        &mut aft,
        json!({
            "id": "hashline-legacy-rejection",
            "command": "tool_call",
            "session_id": SESSION_ID,
            "name": "edit",
            "arguments": {
                "filePath": file,
                "oldString": "omega",
                "newString": "legacy"
            }
        }),
    );
    assert_eq!(legacy_rejection["code"], "hashline_parse_error");

    let undo = send_json(
        &mut aft,
        json!({
            "id": "hashline-undo",
            "command": "tool_call",
            "session_id": SESSION_ID,
            "name": "safety",
            "arguments": { "op": "undo" }
        }),
    );
    assert!(undo["success"].as_bool().unwrap_or(false), "{undo:#}");
    assert_eq!(fs::read(&file).unwrap(), b"alpha\nbeta\n");

    assert!(
        configure_edit_mode(&mut aft, &root, "hashline-configure-off", "default")["success"]
            .as_bool()
            .unwrap_or(false)
    );
    let default_read = send_json(
        &mut aft,
        json!({
            "id": "default-read",
            "command": "tool_call",
            "session_id": SESSION_ID,
            "name": "read",
            "arguments": { "filePath": file }
        }),
    );
    assert!(default_read.get("hashline_tag").is_none());
    assert!(default_read["text"]
        .as_str()
        .unwrap_or_default()
        .starts_with("1: alpha"));
    let default_edit = send_json(
        &mut aft,
        json!({
            "id": "default-edit",
            "command": "tool_call",
            "session_id": SESSION_ID,
            "name": "edit",
            "arguments": {
                "filePath": file,
                "oldString": "alpha",
                "newString": "default"
            }
        }),
    );
    assert!(
        default_edit["success"].as_bool().unwrap_or(false),
        "{default_edit:#}"
    );
    assert_eq!(fs::read(&file).unwrap(), b"default\nbeta\n");

    assert!(aft.shutdown().success());
}

fn configure_edit_mode(aft: &mut AftProcess, root: &Path, id: &str, edit_mode: &str) -> Value {
    send_json(
        aft,
        json!({
            "id": id,
            "command": "configure",
            "session_id": SESSION_ID,
            "project_root": root,
            "harness": "opencode",
            "edit_slot_survives": true,
            "config": [{
                "tier": "project",
                "source": root.join(".cortexkit/aft.jsonc"),
                "doc": json!({
                    "edit_mode": edit_mode,
                    "indexes": { "trigram": false, "semantic": false }
                }).to_string()
            }]
        }),
    )
}

#[cfg(unix)]
#[test]
fn hashline_tool_call_partial_edit_displays_only_confirmed_diff() {
    use std::fmt::Write;
    use std::os::unix::fs::PermissionsExt;

    let project = parity_project();
    let root = fs::canonicalize(project.path()).unwrap();
    let locked = root.join("locked");
    fs::create_dir(&locked).unwrap();
    let paths = ["a.txt", "locked/b.txt", "c.txt"];
    for path in paths {
        fs::write(root.join(path), "old\n").unwrap();
    }
    let mut aft = AftProcess::spawn();
    let configured = configure_edit_mode(&mut aft, &root, "hashline-configure-partial", "hashline");
    assert_eq!(configured["success"], true, "{configured:#}");

    let mut patch = String::new();
    for path in paths {
        let read = send_json(
            &mut aft,
            json!({
                "id": format!("hashline-read-{path}"),
                "command": "tool_call",
                "session_id": SESSION_ID,
                "name": "read",
                "arguments": { "path": root.join(path) }
            }),
        );
        assert_eq!(read["success"], true, "{read:#}");
        let tag = read["hashline_tag"].as_str().expect("tagged read");
        writeln!(patch, "[{path}#{tag}]\nPUT 1:\n+new").unwrap();
    }

    let locked_file = locked.join("b.txt");
    // A read-only directory blocks atomic replacement, but a writable file can
    // still be rewritten in place. Block both paths to force a failed write.
    let original_permissions = [(&locked_file, 0o444), (&locked, 0o555)].map(|(path, mode)| {
        let permissions = fs::metadata(path).unwrap().permissions();
        fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
        (path, permissions)
    });
    // A privileged process can bypass mode bits and cannot exercise this failure.
    if fs::File::create(locked.join("write-probe")).is_ok()
        || fs::OpenOptions::new()
            .write(true)
            .open(&locked_file)
            .is_ok()
    {
        for (path, permissions) in original_permissions {
            fs::set_permissions(path, permissions).unwrap();
        }
        eprintln!("skipping read-only fixture: the process can still write to it");
        assert!(aft.shutdown().success());
        return;
    }
    let edit = send_json(
        &mut aft,
        json!({
            "id": "hashline-partial-edit",
            "command": "tool_call",
            "session_id": SESSION_ID,
            "name": "edit",
            "arguments": { "patch": patch }
        }),
    );
    for (path, permissions) in original_permissions {
        fs::set_permissions(path, permissions).unwrap();
    }

    assert_eq!(edit["success"], true, "{edit:#}");
    assert_eq!(edit["complete"], false, "{edit:#}");
    assert_eq!(edit["partial"], true, "{edit:#}");
    assert_eq!(edit["stop_reason"], "failed_write", "{edit:#}");
    assert!(edit["output"]
        .as_str()
        .unwrap()
        .starts_with("1 of 3 files applied"));
    for (path, expected) in paths.into_iter().zip(["new\n", "old\n", "old\n"]) {
        assert_eq!(fs::read_to_string(root.join(path)).unwrap(), expected);
    }

    let rows = edit["metadata"]["files"].as_array().unwrap();
    assert_eq!(rows.len(), 3);
    assert_eq!(rows[0]["relativePath"], "a.txt");
    assert_eq!(rows[0]["additions"], 1);
    assert_eq!(rows[0]["deletions"], 1);
    let diff = edit["metadata"]["diff"].as_str().unwrap();
    assert!(diff.contains("@@ -1 +1 @@\n-old\n+new\n"));
    assert_eq!(diff, rows[0]["patch"].as_str().unwrap());
    for (row, path, classification, state) in [
        (
            &rows[1],
            "locked/b.txt",
            "failed_write",
            "unknown_possibly_mutated",
        ),
        (&rows[2], "c.txt", "not_attempted", "unmutated"),
    ] {
        assert_eq!(row["relativePath"], path);
        assert_eq!(row["classification"], classification);
        assert_eq!(row["mutation_state"], state);
        assert_eq!(row["patch"], "");
        assert_eq!(row["additions"], 0);
        assert_eq!(row["deletions"], 0);
    }
    assert!(aft.shutdown().success());
}

#[test]
fn hashline_display_distinguishes_empty_files_from_removed_paths() {
    let project = parity_project();
    let root = fs::canonicalize(project.path()).expect("canonical project");
    let mut aft = AftProcess::spawn();
    let configured = configure_edit_mode(&mut aft, &root, "hashline-display-configure", "hashline");
    assert_eq!(configured["success"], true, "{configured:#}");

    let cases = [
        ("cut.txt", "old\n", "CUT 1", Some(""), "update"),
        ("remove.txt", "old\n", "REM", None, "delete"),
        ("fill.txt", "", "PUT 0:\n+new", Some("new\n"), "update"),
    ];
    for (name, before, directive, after, operation) in cases {
        let file = root.join(name);
        fs::write(&file, before).unwrap();
        let read = send_json(
            &mut aft,
            json!({
                "id": format!("read-{name}"), "command": "tool_call", "session_id": SESSION_ID,
                "name": "read", "arguments": { "path": file }
            }),
        );
        assert_eq!(read["success"], true, "{read:#}");
        let tag = read["hashline_tag"].as_str().expect("hashline read tag");
        let edit = send_json(
            &mut aft,
            json!({
                "id": format!("edit-{name}"), "command": "tool_call", "session_id": SESSION_ID,
                "name": "edit", "arguments": { "patch": format!("[{name}#{tag}]\n{directive}\n") }
            }),
        );
        assert_eq!(edit["complete"], true, "{edit:#}");
        let final_tag_line = if let Some(after) = after {
            assert_eq!(fs::read_to_string(&file).unwrap(), after);
            let tag = aft::hashline::scan::scan_bytes(after.as_bytes()).tag;
            format!("[{name}#{tag}]")
        } else {
            assert_eq!(
                fs::read(&file).unwrap_err().kind(),
                std::io::ErrorKind::NotFound
            );
            "source path removed; no final tag".to_string()
        };
        let rows = edit["metadata"]["files"].as_array().expect("display files");
        assert_eq!(rows.len(), 1);
        let row = &rows[0];
        let (hunk, additions, deletions) = if before.is_empty() {
            ("@@ -0,0 +1 @@\n+new\n", 1, 0)
        } else {
            ("@@ -1 +0,0 @@\n-old\n", 0, 1)
        };
        assert_eq!(row["relativePath"], name);
        assert_eq!(row["type"], operation, "{name}");
        assert_eq!(row["additions"], additions);
        assert_eq!(row["deletions"], deletions);
        let patch = format!(
            "Index: {name}\n{}\n--- {name}\n+++ {name}\n{hunk}",
            "=".repeat(67)
        );
        assert_eq!(row["patch"], patch);
        assert_eq!(edit["metadata"]["diff"], patch);
        let op_id = edit["op_id"].as_str().expect("applied edit op id");
        assert_eq!(
            edit["text"],
            format!("1 of 1 files applied\nprimary {name}: applied (applied)\n{final_tag_line}\nop_id: {op_id}")
        );
    }
    assert!(aft.shutdown().success());
}

#[test]
fn plugin_harness_without_edit_registration_fails_safe_to_default_once() {
    let project = parity_project();
    let root = std::fs::canonicalize(project.path()).expect("canonical project");
    let file = root.join("default.txt");
    fs::write(&file, "alpha\nbeta\n").expect("write default fixture");
    let mut aft = AftProcess::spawn();

    let configure = send_json(
        &mut aft,
        json!({
            "id": "unregistered-configure",
            "command": "configure",
            "session_id": SESSION_ID,
            "project_root": root,
            "harness": "opencode",
            "config": [{
                "tier": "project",
                "source": root.join(".cortexkit/aft.jsonc"),
                "doc": json!({
                    "edit_mode": "hashline",
                    "indexes": { "trigram": false, "semantic": false }
                }).to_string()
            }]
        }),
    );
    assert!(configure["success"].as_bool().unwrap_or(false));
    assert_eq!(configure["warnings"][0]["code"], "hashline_downgraded");

    let first = send_json(
        &mut aft,
        json!({
            "id": "unregistered-default-first",
            "command": "tool_call",
            "session_id": SESSION_ID,
            "name": "edit",
            "arguments": {
                "path": file,
                "edits": [{ "oldString": "alpha", "newString": "default" }]
            }
        }),
    );
    assert!(first["success"].as_bool().unwrap_or(false), "{first:#}");
    assert!(first.get("warnings").is_none(), "{first:#}");
    assert!(!first["text"]
        .as_str()
        .unwrap_or_default()
        .contains("Hashline mode was downgraded"));

    let second = send_json(
        &mut aft,
        json!({
            "id": "unregistered-default-second",
            "command": "tool_call",
            "session_id": SESSION_ID,
            "name": "edit",
            "arguments": {
                "path": file,
                "edits": [{ "oldString": "default", "newString": "still-default" }]
            }
        }),
    );
    assert!(second["success"].as_bool().unwrap_or(false), "{second:#}");
    assert!(second.get("warnings").is_none(), "{second:#}");
    assert!(!second["text"]
        .as_str()
        .unwrap_or_default()
        .contains("Hashline mode was downgraded"));

    let patch = send_json(
        &mut aft,
        json!({
            "id": "unregistered-patch",
            "command": "tool_call",
            "session_id": SESSION_ID,
            "name": "edit",
            "arguments": { "patch": "[default.txt#STALE]\nPUT 1:\n+blocked" }
        }),
    );
    assert!(!patch["success"].as_bool().unwrap_or(true), "{patch:#}");
    assert_ne!(patch["code"], "hashline_parse_error");
    assert_eq!(fs::read_to_string(file).unwrap(), "still-default\nbeta\n");

    assert!(aft.shutdown().success());
}

#[test]
fn known_tool_translate_errors_surface_as_invalid_request() {
    let mut aft = AftProcess::spawn();
    for (label, name, arguments, expected_message) in [
        (
            "callgraph-missing-op",
            "callgraph",
            json!({}),
            "'op' is required",
        ),
        (
            "zoom-mutually-exclusive-targets",
            "zoom",
            json!({"filePath": "src/main.ts", "url": "https://example.com/doc", "symbols": "run"}),
            "Conflicting 'filePath' location 'src/main.ts' and 'url' 'https://example.com/doc'",
        ),
        (
            "apply-patch-missing-patch-text",
            "apply_patch",
            json!({}),
            "apply_patch: missing required param 'patchText'",
        ),
    ] {
        let response = send_json(
            &mut aft,
            json!({
                "id": format!("tool-call-{label}"),
                "command": "tool_call",
                "session_id": SESSION_ID,
                "name": name,
                "arguments": arguments,
            }),
        );
        assert_eq!(response["success"], false, "expected failure: {response:#}");
        assert_eq!(
            response["code"], "invalid_request",
            "translation errors for known tools must not fall through to raw dispatch: {response:#}"
        );
        assert!(
            response["message"]
                .as_str()
                .unwrap_or_default()
                .contains(expected_message),
            "message should include {expected_message:?}: {response:#}"
        );
    }
    assert!(aft.shutdown().success());
}

#[test]
fn edit_contract_translation_preserves_exact_code_then_message() {
    let mut aft = AftProcess::spawn();
    let cases = [
        (
            "no-mode",
            json!({"path": "src/main.ts"}),
            "edit: exactly one of `appendContent`, `edits`, or `symbol` plus `content` is required. Omit unused optional fields entirely; do not send empty strings or empty arrays for them.",
        ),
        (
            "top-level-start-line",
            json!({"path": "src/main.ts", "startLine": 1}),
            "edit: top-level 'startLine' are invalid; line-range fields are valid only inside 'edits[]'. Use edits: [{ startLine, endLine, content }].",
        ),
        (
            "occurrence-zero",
            json!({"path": "src/main.ts", "edits": [{"oldString": "value", "occurrence": 0}]}),
            "edit: edits[0].occurrence must be a positive integer",
        ),
        (
            "replace-all-occurrence-conflict",
            json!({"path": "src/main.ts", "edits": [{"oldString": "value", "replaceAll": true, "occurrence": 1}]}),
            "edit: edits[0] cannot contain both 'replaceAll' and 'occurrence'",
        ),
    ];

    for (label, arguments, expected_message) in cases {
        let response = send_json(
            &mut aft,
            json!({
                "id": format!("tool-call-edit-contract-{label}"),
                "command": "tool_call",
                "session_id": SESSION_ID,
                "name": "edit",
                "arguments": arguments,
            }),
        );
        assert_eq!(response["success"], false, "expected failure: {response:#}");
        assert_eq!(
            response["code"], "invalid_request",
            "wrong code: {response:#}"
        );
        assert_eq!(
            response["message"], expected_message,
            "normalized contract message drifted for {label}: {response:#}"
        );
    }
    assert!(aft.shutdown().success());
}

#[test]
fn edit_tool_call_applies_edits_with_empty_optional_mode_sentinels() {
    let project = parity_project();
    let target = project.path().join("src/example.ts");
    fs::create_dir_all(target.parent().expect("example parent")).expect("create src directory");
    fs::write(&target, "const value = old;\n").expect("write edit fixture");

    let mut aft = AftProcess::spawn();
    configure_project(&mut aft, project.path(), "cfg-edit-empty-sentinels");
    let response = send_json(
        &mut aft,
        json!({
            "id": "tool-call-edit-empty-sentinels",
            "command": "tool_call",
            "session_id": SESSION_ID,
            "name": "edit",
            "arguments": {
                "filePath": "src/example.ts",
                "edits": [{ "oldString": "old", "newString": "new" }],
                "appendContent": "",
                "symbol": "",
                "content": "",
            },
        }),
    );

    assert_eq!(response["success"], true, "edit failed: {response:#}");
    assert_eq!(
        fs::read_to_string(target).expect("read edited fixture"),
        "const value = new;\n"
    );
    assert!(aft.shutdown().success());
}

#[test]
fn edit_tool_call_applies_find_replace_with_empty_line_range_sentinels() {
    let project = parity_project();
    let target = project.path().join("src/example.ts");
    fs::create_dir_all(target.parent().expect("example parent")).expect("create src directory");
    fs::write(&target, "const value = before;\n").expect("write edit fixture");

    let mut aft = AftProcess::spawn();
    configure_project(&mut aft, project.path(), "cfg-edit-find-range-sentinels");
    let response = send_json(
        &mut aft,
        json!({
            "id": "tool-call-edit-find-range-sentinels",
            "command": "tool_call",
            "session_id": SESSION_ID,
            "name": "edit",
            "arguments": {
                "filePath": "src/example.ts",
                "edits": [{
                    "oldString": "before",
                    "newString": "after",
                    "startLine": 1,
                    "endLine": 1,
                    "content": "",
                }],
            },
        }),
    );

    assert_eq!(response["success"], true, "edit failed: {response:#}");
    assert_eq!(
        fs::read_to_string(target).expect("read edited fixture"),
        "const value = after;\n"
    );
    assert!(aft.shutdown().success());
}

#[test]
fn edit_tool_call_applies_line_range_edit_with_find_replace_sentinels() {
    let project = parity_project();
    let target = project.path().join("src/example.ts");
    fs::create_dir_all(target.parent().expect("example parent")).expect("create src directory");
    let original = (1..14)
        .map(|line| format!("line {line}\n"))
        .chain(std::iter::once("const value = old;\n".to_string()))
        .collect::<String>();
    fs::write(&target, original).expect("write edit fixture");

    let mut aft = AftProcess::spawn();
    configure_project(&mut aft, project.path(), "cfg-edit-line-range-sentinels");
    let response = send_json(
        &mut aft,
        json!({
            "id": "tool-call-edit-line-range-sentinels",
            "command": "tool_call",
            "session_id": SESSION_ID,
            "name": "edit",
            "arguments": {
                "filePath": "src/example.ts",
                "edits": [{
                    "content": "const value = new;",
                    "startLine": 14,
                    "endLine": 14,
                    "oldString": "",
                    "newString": "",
                    "replaceAll": false,
                    "occurrence": 1,
                }],
            },
        }),
    );

    assert_eq!(response["success"], true, "edit failed: {response:#}");
    assert_eq!(
        fs::read_to_string(target).expect("read edited fixture"),
        (1..14)
            .map(|line| format!("line {line}\n"))
            .chain(std::iter::once("const value = new;\n".to_string()))
            .collect::<String>(),
    );
    assert!(aft.shutdown().success());
}

#[test]
fn unsupported_translate_tools_still_raw_dispatch_native_commands() {
    let project = parity_project();
    let mut aft = AftProcess::spawn();
    let response = send_json(
        &mut aft,
        json!({
            "id": "tool-call-native-configure",
            "command": "tool_call",
            "session_id": SESSION_ID,
            "name": "configure",
            "arguments": {
                "project_root": project.path().to_string_lossy(),
                "harness": "opencode",
                "config": crate::helpers::user_config(json!({
                    "indexes": { "trigram": false, "semantic": false, "callgraph": false }
                }))
            }
        }),
    );
    assert_eq!(
        response["success"], true,
        "configure raw dispatch failed: {response:#}"
    );
    assert!(
        response["text"].is_string(),
        "raw-dispatched native tool_call should still carry rendered text: {response:#}"
    );
    assert!(aft.shutdown().success());
}

#[test]
fn tool_call_rejects_missing_or_invalid_name() {
    let mut aft = AftProcess::spawn();
    for request in [
        json!({"id": "tool-call-missing-name", "command": "tool_call", "arguments": {}}),
        json!({"id": "tool-call-invalid-name", "command": "tool_call", "name": 7, "arguments": {}}),
    ] {
        let response = send_json(&mut aft, request);
        assert_eq!(response["success"], false, "expected failure: {response:#}");
        assert_eq!(
            response["code"], "invalid_request",
            "wrong code: {response:#}"
        );
        assert!(
            response["message"]
                .as_str()
                .unwrap_or_default()
                .contains("name"),
            "message should mention the invalid name field: {response:#}"
        );
    }
    assert!(aft.shutdown().success());
}

fn glob_parity_case() -> ParityCase {
    ParityCase {
        label: "glob_matches",
        tool: "glob",
        arguments: json!({"pattern": "**/*.txt", "path": "src"}),
    }
}

fn parity_cases() -> Vec<ParityCase> {
    vec![
        ParityCase {
            label: "read_text_file",
            tool: "read",
            arguments: json!({"filePath": "src/read.txt"}),
        },
        ParityCase {
            label: "grep_matches",
            tool: "grep",
            arguments: json!({"pattern": "needle", "path": "src"}),
        },
        glob_parity_case(),
        ParityCase {
            label: "search_literal",
            tool: "search",
            arguments: json!({"query": "needle", "hint": "literal", "topK": 5}),
        },
        ParityCase {
            label: "search_empty_path_sentinel",
            tool: "search",
            arguments: json!({"query": "needle", "path": ""}),
        },
        ParityCase {
            label: "inspect_todos",
            tool: "inspect",
            arguments: json!({"sections": "todos", "scope": "src", "topK": 5}),
        },
        ParityCase {
            label: "status_snapshot",
            tool: "status",
            arguments: json!({}),
        },
        ParityCase {
            label: "write_create_file",
            tool: "write",
            arguments: json!({"filePath": "src/new.txt", "content": "created by tool_call parity\n"}),
        },
        ParityCase {
            label: "edit_replace_string",
            tool: "edit",
            arguments: json!({"filePath": "src/edit.txt", "oldString": "old", "newString": "new"}),
        },
        ParityCase {
            label: "edit_ambiguous_match",
            tool: "edit",
            arguments: json!({
                "filePath": "src/edit_ambiguous.txt",
                "edits": [{"oldString": "same", "newString": "new"}]
            }),
        },
        ParityCase {
            label: "apply_patch_update",
            tool: "apply_patch",
            arguments: json!({"patchText": "*** Begin Patch\n*** Update File: src/patch.txt\n@@\n-before\n+after\n*** End Patch"}),
        },
        ParityCase {
            label: "read_missing_file_error",
            tool: "read",
            arguments: json!({"filePath": "src/missing.txt"}),
        },
        ParityCase {
            label: "conflicts_not_git_repo_error",
            tool: "conflicts",
            arguments: json!({}),
        },
        ParityCase {
            label: "zoom_single_symbol",
            tool: "zoom",
            arguments: json!({"filePath": "src/zoom.ts", "symbols": "helper", "contextLines": 1}),
        },
        ParityCase {
            label: "zoom_multi_symbol_partial",
            tool: "zoom",
            arguments: json!({"filePath": "src/zoom.ts", "symbols": ["helper", "missingSymbol"]}),
        },
        ParityCase {
            label: "zoom_multi_target_all_success",
            tool: "zoom",
            arguments: json!({
                "targets": [
                    {"filePath": "src/zoom.ts", "symbol": "helper"},
                    {"filePath": "src/zoom_other.ts", "symbol": "otherHelper"}
                ],
                "callgraph": true
            }),
        },
        ParityCase {
            label: "safety_list_empty",
            tool: "safety",
            arguments: json!({"op": "list"}),
        },
    ]
}

fn create_fixture_project(root: &Path, glob_mtimes: GlobMtimeProfile) {
    fs::create_dir_all(root.join("src")).expect("create src dir");
    fs::create_dir_all(root.join("docs")).expect("create docs dir");
    fs::write(
        root.join("src/read.txt"),
        "alpha\nneedle in a haystack\nomega\n",
    )
    .expect("write read fixture");
    fs::write(root.join("src/search.txt"), "another needle\n").expect("write search fixture");
    fs::write(root.join("src/edit.txt"), "replace old value\n").expect("write edit fixture");
    fs::write(root.join("src/edit_ambiguous.txt"), "same same\n")
        .expect("write ambiguous edit fixture");
    fs::write(root.join("src/patch.txt"), "before\n").expect("write patch fixture");
    fs::write(
        root.join("src/todos.rs"),
        "// TODO: keep the parity fixture visible to inspect\nfn main() {}\n",
    )
    .expect("write todo fixture");
    fs::write(
        root.join("src/zoom.ts"),
        "export function helper(): string {\n  return 'ok';\n}\n\nexport function caller(): string {\n  return helper();\n}\n",
    )
    .expect("write zoom fixture");
    fs::write(
        root.join("src/zoom_other.ts"),
        "export function otherHelper(): string {\n  return 'other';\n}\n",
    )
    .expect("write zoom multi-target fixture");
    fs::write(root.join("docs/zoom.md"), "# Zoom Doc\n\nIntro line\n")
        .expect("write zoom docs fixture");

    // The parity processes use separate project directories, while glob's public
    // order depends on metadata. Give corresponding files the same profile so the
    // test compares dispatch routes rather than filesystem timestamp granularity.
    for (fixture, distinct_offset) in [
        ("src/read.txt", 500),
        ("src/edit_ambiguous.txt", 400),
        ("src/search.txt", 300),
        ("src/edit.txt", 200),
        ("src/patch.txt", 100),
    ] {
        let offset = match glob_mtimes {
            GlobMtimeProfile::Distinct => distinct_offset,
            GlobMtimeProfile::Equal => 0,
        };
        let mtime = filetime::FileTime::from_unix_time(1_700_000_000 + offset, 0);
        filetime::set_file_mtime(root.join(fixture), mtime).expect("pin glob fixture mtime");
    }
}

fn configure_project(aft: &mut AftProcess, root: &Path, id: &str) {
    let response = send_json(
        aft,
        json!({
            "id": id,
            "command": "configure",
            "harness": "opencode",
            "project_root": root.to_string_lossy(),
            "config": crate::helpers::user_config(json!({
                "indexes": { "trigram": false, "semantic": false, "callgraph": false }
            })),
        }),
    );
    assert_eq!(response["success"], true, "configure failed: {response:#}");
    // A successful configure acknowledges the request. Compare tool replies
    // only after its requested project is active and not in degraded mode.
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let status = send_json(
            aft,
            json!({"id": format!("{id}-ready"), "command": "status"}),
        );
        assert_eq!(status["success"], true, "{status}");
        if status["project_root"] == root.to_string_lossy().as_ref() && status["degraded"] == false
        {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "fixture configure did not settle: {status}"
        );
        thread::sleep(Duration::from_millis(10));
    }
}

fn direct_request(id: &str, tool: &str, arguments: &Value, project_root: &Path) -> Value {
    let translated = subc_translate_with_context(
        tool,
        arguments,
        project_root,
        TranslateContext {
            diagnostics_on_edit: false,
            preview: false,
            effective_hashline: false,
        },
    )
    .unwrap_or_else(|error| panic!("translate {tool} failed: {}", error.message));
    let mut request = translated.args;
    request.insert("id".to_string(), Value::String(id.to_string()));
    request.insert("command".to_string(), Value::String(translated.command));
    request.insert(
        "session_id".to_string(),
        Value::String(SESSION_ID.to_string()),
    );
    Value::Object(request)
}

fn send_json(aft: &mut AftProcess, request: Value) -> Value {
    aft.send(&serde_json::to_string(&request).expect("serialize request"))
}

fn formatted_text_from_direct_response(
    tool: &str,
    arguments: &Value,
    project_root: &Path,
    direct_response: &Value,
) -> String {
    let response = response_from_wire(direct_response);
    let context = FormatContext::from_tool_call(tool, arguments, project_root);
    format_response_with_context(tool, &response, &context)
}

fn response_from_wire(value: &Value) -> Response {
    let object = value.as_object().expect("response is object");
    let id = object
        .get("id")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let success = object
        .get("success")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let mut data = Map::new();
    for (key, value) in object {
        if key != "id" && key != "success" {
            data.insert(key.clone(), value.clone());
        }
    }
    Response {
        id,
        success,
        data: Value::Object(data),
        notices: Default::default(),
    }
}

fn normalized_envelope(mut value: Value, project_root: &Path, cache_dir: &Path) -> Value {
    normalize_value(&mut value, project_root, cache_dir);
    value
}

fn normalize_status_admission_clocks(value: &mut Value) {
    // Older status replies have no folder diagnostics. When present, only
    // the independent observation clocks differ between the two processes.
    let Some(folder) = value.get_mut("folder") else {
        return;
    };
    assert!(
        folder.is_object(),
        "status folder diagnostics must be an object"
    );
    assert!(
        folder
            .get("observed_at_ms")
            .and_then(Value::as_u64)
            .is_some(),
        "status folder observed_at_ms must be a present non-negative integer"
    );
    assert!(
        folder
            .get("coverage")
            .and_then(|coverage| coverage.get("elapsed_ms"))
            .and_then(Value::as_u64)
            .is_some(),
        "status folder coverage.elapsed_ms must be a present non-negative integer"
    );
    folder["observed_at_ms"] = json!("<observed_at_ms>");
    folder["coverage"]["elapsed_ms"] = json!("<elapsed_ms>");
}

#[test]
fn status_admission_clocks_are_optional_on_old_engine_and_only_clocks_are_masked() {
    let mut old = json!({"success": true, "state": "ready"});
    let before = old.clone();
    normalize_status_admission_clocks(&mut old);
    assert_eq!(old, before);
    let original = json!({"folder": {
        "state": "decided", "reason": "root_marker", "observed_at_ms": 100,
        "observed": {"eligible_source_files": 2},
        "coverage": {"complete": false, "time_budget_ms": 100, "elapsed_ms": 1}
    }, "other_status_fact": 7});
    let mut expected = original.clone();
    normalize_status_admission_clocks(&mut expected);
    let mut clocks = original.clone();
    clocks["folder"]["observed_at_ms"] = json!(200);
    clocks["folder"]["coverage"]["elapsed_ms"] = json!(5);
    normalize_status_admission_clocks(&mut clocks);
    assert_eq!(clocks, expected);
    for (path, replacement) in [
        ("/folder/state", json!("pending")),
        ("/folder/reason", json!("no_project_evidence")),
        ("/folder/observed/eligible_source_files", json!(3)),
        ("/folder/coverage/time_budget_ms", json!(200)),
        ("/other_status_fact", json!(8)),
    ] {
        let mut changed = original.clone();
        *changed.pointer_mut(path).unwrap() = replacement;
        normalize_status_admission_clocks(&mut changed);
        assert_ne!(changed, expected, "{path}");
    }
}

#[test]
fn status_admission_clock_normalization_rejects_missing_and_malformed_fields() {
    let original = json!({"folder": {"observed_at_ms": 0, "coverage": {"elapsed_ms": 0}}});
    for path in ["/folder/observed_at_ms", "/folder/coverage/elapsed_ms"] {
        for replacement in [Value::Null, json!(-1), json!(1.5), json!("1")] {
            let mut malformed = original.clone();
            *malformed.pointer_mut(path).unwrap() = replacement;
            assert!(
                std::panic::catch_unwind(move || normalize_status_admission_clocks(&mut malformed))
                    .is_err()
            );
        }
    }
    for key in ["observed_at_ms", "coverage"] {
        let mut missing = original.clone();
        missing["folder"].as_object_mut().unwrap().remove(key);
        assert!(
            std::panic::catch_unwind(move || normalize_status_admission_clocks(&mut missing))
                .is_err()
        );
    }
    let mut missing_elapsed = original;
    missing_elapsed["folder"]["coverage"]
        .as_object_mut()
        .unwrap()
        .remove("elapsed_ms");
    assert!(
        std::panic::catch_unwind(move || normalize_status_admission_clocks(&mut missing_elapsed))
            .is_err()
    );
}

fn assert_lifecycle_census_presence(response: &Value) {
    for (section, fields) in [
        (
            "lsp",
            &[
                "children_total",
                "children_by_root",
                "children_without_client",
                "children_with_deleted_cwd",
            ][..],
        ),
        ("threads", &["total", "classified", "by_class"][..]),
        (
            "sqlite",
            &[
                "open_connections",
                "open_by_store",
                "uninstrumented_openers",
            ][..],
        ),
        ("children", &["detached_total"][..]),
        ("fds", &["open", "soft_limit"][..]),
    ] {
        let value = response.get(section).unwrap_or_else(|| {
            panic!("status response omitted lifecycle section {section}: {response:#}")
        });
        for field in fields {
            assert!(
                value.get(*field).is_some(),
                "status response omitted {section}.{field}: {response:#}"
            );
        }
    }
}

fn normalize_value(value: &mut Value, project_root: &Path, cache_dir: &Path) {
    match value {
        Value::String(text) => *text = normalize_text(text, project_root, cache_dir),
        Value::Array(items) => {
            for item in items {
                normalize_value(item, project_root, cache_dir);
            }
        }
        Value::Object(map) => {
            // Memory attribution is sampled independently in the direct and
            // tool_call processes. Preserve its schema and platform support
            // while masking volatile counts and allocator sampling readiness.
            if let Some(memory) = map.get_mut("memory") {
                mask_memory_snapshot(memory);
            }
            // Lifecycle counters are sampled by the health rollup independently
            // in each process. Mask VALUES while retaining the full nested
            // schema, so parity still fails if a required census field vanishes.
            mask_lifecycle_census(map);
            // These fields are intentionally volatile: grep reports wall-clock timing,
            // backup ids are per-operation identifiers, cache keys derive from the
            // temporary root path, and `tier2_last_run` is a wall-clock unix-seconds
            // stamp the inspect scanner sets independently in each process — the direct
            // and tool_call runs each trigger their own tier2 scan, so under CI load the
            // two stamps can straddle a one-second tick (same flake class as the
            // callgraph `indexed_at`/`updated_at` columns). The parity assertion keeps
            // every stable field intact.
            for key in [
                "search_ms",
                "backup_id",
                "project_cache_key",
                "tier2_last_run",
                // The artifact-owner block reports the cache key (derived from
                // the temp root path, differs per process) and the manifest
                // path (under the temp storage dir, outside root masking).
                "project_key",
                "manifest_path",
                "owner_project_scope_key",
                // Callgraph write instrumentation counts real commits inside a
                // rolling 60s window; the direct and tool_call processes each
                // run their own store setup, so under CI load their commit
                // counts and byte totals legitimately diverge. The FIELDS'
                // presence stays asserted (always-present-total contract);
                // only the sampled values are masked.
                "callgraph_commits_60s_total",
                "callgraph_pages_or_bytes_written_60s_total",
                "callgraph_commits_60s",
                "callgraph_pages_or_bytes_written_60s",
                "callgraph_repair_entries_60s_total",
                "callgraph_repair_entries_60s",
                // Semantic embedding advances independently in each parity
                // process. Preserve the progress schema while masking sampled
                // counts that may differ at the same status snapshot.
                "embedded_chunks",
                "total_chunks",
                "current_batch",
                "total_batches",
            ] {
                if map.contains_key(key) {
                    map.insert(key.to_string(), Value::String(format!("<{key}>")));
                }
            }
            for value in map.values_mut() {
                normalize_value(value, project_root, cache_dir);
            }
        }
        Value::Null | Value::Bool(_) | Value::Number(_) => {}
    }
}

fn mask_lifecycle_census(map: &mut Map<String, Value>) {
    for key in ["lsp", "threads", "sqlite", "children", "fds"] {
        if let Some(value) = map.get_mut(key) {
            mask_lifecycle_numbers(value);
        }
    }
}

fn mask_lifecycle_numbers(value: &mut Value) {
    match value {
        Value::Number(_) => *value = Value::String("<lifecycle_number>".to_string()),
        Value::Array(values) => values.iter_mut().for_each(mask_lifecycle_numbers),
        Value::Object(values) => values.values_mut().for_each(mask_lifecycle_numbers),
        Value::Null | Value::Bool(_) | Value::String(_) => {}
    }
}

fn allocator_parity_memory(status: &str) -> Value {
    let measured = status == "measured";
    let mut allocator = json!({
        "status": status,
        "bytes_in_use": if measured { Some(100) } else { None },
        "size_allocated": if measured { Some(140) } else { None },
        "retained_slack_bytes": if measured { Some(40) } else { None },
        "retained_slack_label": aft::memory::ALLOCATOR_SLACK_LABEL,
    });
    if !measured {
        allocator["not_estimated"] = json!("allocator_observation_unavailable");
    }
    json!({"process": {
        "allocator": allocator,
        "allocator_slack_measured": measured,
        "allocator_observation_age_ms": if measured { Some(10) } else { None },
    }})
}

#[test]
fn allocator_parity_normalizes_cold_and_measured_observations() {
    let mut measured = allocator_parity_memory("measured");
    let mut cold = allocator_parity_memory("unavailable");
    mask_memory_snapshot(&mut measured);
    mask_memory_snapshot(&mut cold);
    assert_eq!(measured, cold);
    assert_eq!(
        measured,
        json!({"process": {
            "allocator": {
                "status": "<allocator_observation>",
                "bytes_in_use": "<memory_number>",
                "size_allocated": "<memory_number>",
                "retained_slack_bytes": "<memory_number>",
                "retained_slack_label": aft::memory::ALLOCATOR_SLACK_LABEL,
            },
            "allocator_slack_measured": "<allocator_slack_measured>",
            "allocator_observation_age_ms": "<memory_number>",
        }})
    );
}

#[test]
fn allocator_parity_preserves_unsupported_and_unknown_statuses() {
    let mut measured = allocator_parity_memory("measured");
    mask_memory_snapshot(&mut measured);
    for status in ["not_estimated_on_this_platform", "unexpected_status"] {
        let mut other = allocator_parity_memory(status);
        // Test the class comparison independently of the macOS-only rejection.
        mask_memory_snapshot_for_platform(&mut other, false);
        assert_ne!(measured, other, "must preserve {status}");
    }
}

#[test]
#[should_panic(expected = "macOS allocator must not be reported as unsupported")]
fn allocator_parity_rejects_unsupported_status_on_macos() {
    let mut memory = allocator_parity_memory("not_estimated_on_this_platform");
    mask_memory_snapshot_for_platform(&mut memory, true);
}

#[test]
fn allocator_parity_preserves_missing_fields_and_slack_label() {
    let mut measured = allocator_parity_memory("measured");
    mask_memory_snapshot(&mut measured);
    for field in ["bytes_in_use", "size_allocated", "retained_slack_bytes"] {
        let mut missing = allocator_parity_memory("unavailable");
        missing["process"]["allocator"]
            .as_object_mut()
            .unwrap()
            .remove(field);
        mask_memory_snapshot(&mut missing);
        assert_ne!(measured, missing, "must preserve missing {field}");
    }
    let mut mislabeled = allocator_parity_memory("unavailable");
    mislabeled["process"]["allocator"]["retained_slack_label"] = json!("resident memory");
    mask_memory_snapshot(&mut mislabeled);
    assert_ne!(measured, mislabeled);
}

fn mask_memory_snapshot(memory: &mut Value) {
    mask_memory_snapshot_for_platform(memory, cfg!(target_os = "macos"));
}

fn mask_memory_snapshot_for_platform(memory: &mut Value, require_macos_allocator: bool) {
    if let Some(process) = memory.get_mut("process").and_then(Value::as_object_mut) {
        if let Some(allocator) = process.get_mut("allocator").and_then(Value::as_object_mut) {
            let status = allocator.get("status").and_then(Value::as_str);
            if require_macos_allocator {
                assert_ne!(
                    status,
                    Some("not_estimated_on_this_platform"),
                    "macOS allocator must not be reported as unsupported"
                );
            }
            if matches!(status, Some("measured" | "unavailable")) {
                // Separate processes may sample at different times. Only these
                // two statuses describe sampling readiness rather than support.
                if status == Some("unavailable")
                    && allocator.get("not_estimated").and_then(Value::as_str)
                        == Some("allocator_observation_unavailable")
                {
                    allocator.remove("not_estimated");
                }
                allocator.insert("status".to_string(), json!("<allocator_observation>"));
                for field in ["bytes_in_use", "size_allocated", "retained_slack_bytes"] {
                    if let Some(value) = allocator.get_mut(field) {
                        if value.is_number() || value.is_null() {
                            *value = json!("<memory_number>");
                        }
                    }
                }
                if let Some(value) = process.get_mut("allocator_slack_measured") {
                    if value.is_boolean() {
                        *value = json!("<allocator_slack_measured>");
                    }
                }
                if let Some(value) = process.get_mut("allocator_observation_age_ms") {
                    if value.is_number() || value.is_null() {
                        *value = json!("<memory_number>");
                    }
                }
            }
        }
    }
    if let Some(roots) = memory.get_mut("roots").and_then(Value::as_object_mut) {
        let values = std::mem::take(roots)
            .into_iter()
            .map(|(_, value)| value)
            .collect::<Vec<_>>();
        for (index, value) in values.into_iter().enumerate() {
            roots.insert(format!("<memory_root_{index}>"), value);
        }
    }
    mask_memory_numbers(memory);
}

fn mask_memory_numbers(value: &mut Value) {
    match value {
        Value::Number(_) => *value = Value::String("<memory_number>".to_string()),
        Value::Array(values) => values.iter_mut().for_each(mask_memory_numbers),
        Value::Object(values) => values.values_mut().for_each(mask_memory_numbers),
        Value::Null | Value::Bool(_) | Value::String(_) => {}
    }
}

fn normalize_text(text: &str, project_root: &Path, cache_dir: &Path) -> String {
    // The builder-state honesty detail carries a wall-clock start stamp
    // ("building since <unix> (age_s=<n>)"). The direct and tool_call runs
    // mint their registrations independently, so the stamps can straddle a
    // one-second tick (same class as tier2_last_run above). Mask the values,
    // keep the shape asserted.
    let text = regex::Regex::new(r"building since \d+ \(age_s=\d+\)")
        .expect("static regex")
        .replace_all(text, "building since <ts> (age_s=<n>)")
        .into_owned();
    let text = text.as_str();
    // The trailing AFT status bar is appended by response finalization when a
    // count changes, not by the formatter this test compares. Whether it
    // appears depends on background Tier-2 timing, so drop it here.
    let text = regex::Regex::new(r"\n\n\[AFT E[^\n]*\]$")
        .expect("static regex")
        .replace(text, "")
        .into_owned();
    let text = text.as_str();
    // Base root forms: the raw path plus its canonicalized form (macOS /var ->
    // /private/var, Windows verbatim prefixes, etc.).
    let mut base_roots = vec![
        project_root.to_string_lossy().to_string(),
        cache_dir.to_string_lossy().to_string(),
    ];
    if let Ok(canonical) = fs::canonicalize(project_root) {
        base_roots.push(canonical.to_string_lossy().to_string());
    }
    if let Ok(canonical) = fs::canonicalize(cache_dir) {
        base_roots.push(canonical.to_string_lossy().to_string());
    }
    // Windows: the raw temp root can carry an 8.3 short component
    // (RUNNER~1) while renderers that canonicalize-and-strip (apply_patch
    // diff headers) emit the LONG spelling without the `\\?\` prefix — a
    // form neither the raw nor the verbatim-canonical entry matches. Add the
    // prefix-stripped canonical spellings so those paths mask too.
    for stripped in base_roots
        .iter()
        .filter_map(|root| {
            root.strip_prefix("\\\\?\\UNC\\")
                .map(|rest| format!("\\\\{rest}"))
                .or_else(|| root.strip_prefix("\\\\?\\").map(str::to_string))
        })
        .collect::<Vec<_>>()
    {
        base_roots.push(stripped);
    }

    // The `status` tool is the only spine case rendered via serde_json
    // `to_string_pretty`, which JSON-ESCAPES backslashes — so a Windows root
    // embedded in that blob appears as `C:\\Users\\...` (doubled), not the raw
    // `C:\Users\...` the path yields. Forward-slash `display()` variants also
    // appear in some fields. Mask every form so the two temp-project processes'
    // differing roots all collapse to the same token; otherwise this parity
    // assertion fails Windows-only on `status_snapshot`.
    let mut roots = Vec::new();
    for base in base_roots {
        let escaped = base.replace('\\', "\\\\");
        let slashed = base.replace('\\', "/");
        roots.push(escaped);
        roots.push(slashed);
        roots.push(base);
    }
    // Replace longer forms first so a shorter prefix never shadows a longer
    // match (e.g. the escaped form is longer than the raw form).
    roots.sort_by_key(|root| std::cmp::Reverse(root.len()));
    roots.dedup();

    let mut normalized = text.to_string();
    for root in roots {
        normalized = normalized.replace(&root, "<PROJECT_ROOT>");
    }
    // The status text embeds the artifact-owner block whose key (derived from
    // the temp root path) and manifest path (under the temp storage dir)
    // differ per process — same class as the envelope-level masking above.
    for key in ["project_key", "manifest_path", "owner_project_scope_key"] {
        normalized = mask_json_string_value(&normalized, key);
    }
    // The status formatter appends a compact memory block after the stable
    // pretty-printed status JSON. RSS, estimates, counts, and transient busy
    // states can all differ between the two parity processes.
    if let Some(memory_start) = normalized.find("\n\nMemory:") {
        normalized.truncate(memory_start);
        normalized.push_str("\n\n<MEMORY>");
    }
    normalized
}

/// Replace every `"key": "<anything>"` string value with `"key": "<key>"` in
/// a JSON-ish text blob, without a regex dependency.
fn mask_json_string_value(text: &str, key: &str) -> String {
    let needle = format!("\"{key}\": \"");
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(start) = rest.find(&needle) {
        let value_start = start + needle.len();
        out.push_str(&rest[..value_start]);
        let Some(end) = rest[value_start..].find('"') else {
            rest = &rest[value_start..];
            break;
        };
        out.push_str(&format!("<{key}>"));
        rest = &rest[value_start + end..];
    }
    out.push_str(rest);
    out
}
