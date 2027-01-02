use super::*;
use std::path::Path;

const FIXTURE_ROOT: &str = "/harness-fixture";
const FIXTURE_OUTSIDE: &str = "/harness-outside";

fn substitute(value: &mut Value, from: &str, to: &str) {
    match value {
        Value::String(text) => *text = text.replace(from, to),
        Value::Array(values) => values
            .iter_mut()
            .for_each(|value| substitute(value, from, to)),
        Value::Object(object) => object
            .values_mut()
            .for_each(|value| substitute(value, from, to)),
        _ => {}
    }
}

fn fixtures(app: &str) -> Vec<Value> {
    let vectors = crate::test_helpers::cargo_manifest_dir()
        .join("../../test-vectors/aft-personal-permissions-v1")
        .join(app);
    let mut cases = std::fs::read_dir(vectors)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .collect::<Vec<_>>();
    cases.sort();
    cases
        .into_iter()
        .map(|case| serde_json::from_slice(&std::fs::read(case).unwrap()).unwrap())
        .collect()
}

fn seed(project: &Path, outside: &Path) {
    let source = "export const greeting = 'hello';\n";
    std::fs::create_dir_all(project.join("src")).unwrap();
    std::fs::write(project.join("hello.ts"), source).unwrap();
    std::fs::write(project.join("src/hello.ts"), source).unwrap();
    std::fs::write(project.join("other.txt"), "other\n").unwrap();
    std::fs::create_dir_all(outside.join("closed")).unwrap();
    std::fs::write(outside.join("note.txt"), "hello outside\n").unwrap();
    std::fs::write(outside.join("closed/note.txt"), "closed fixture\n").unwrap();
    for path in [project, outside] {
        let status = std::process::Command::new("git")
            .args(["init", "--quiet", "--template="])
            .arg(path)
            .status()
            .unwrap();
        assert!(status.success());
    }
}

fn dispatch(request: RawRequest, ctx: &AppContext) -> Response {
    match request.command.as_str() {
        "configure" => aft::commands::configure::handle_configure(&request, ctx),
        "bash_write" => aft::commands::bash_write::handle(&request, ctx),
        "powershell" => aft::commands::bash::handle(&request, ctx),
        "undo_preview" => aft::commands::undo::handle_undo_preview(&request, ctx),
        "safety_purge_paths" => {
            aft::commands::safety_purge::handle_safety_purge_paths(&request, ctx)
        }
        "hashline_preflight" => aft::commands::hashline::handle_preflight(&request, ctx),
        "hashline_edit" => aft::commands::hashline::handle_edit(&request, ctx),
        "callers" => aft::commands::callers::handle_callers(&request, ctx),
        "inspect" => aft::commands::inspect::handle_inspect(&request, ctx),
        "semantic_search" => aft::commands::semantic_search::handle_semantic_search(&request, ctx),
        _ => bridge_dispatch(request, ctx),
    }
}

fn install_fakes(root: &Path) -> Vec<EnvVarGuard> {
    use std::os::unix::fs::PermissionsExt;
    let bin = root.join("sample-bin");
    std::fs::create_dir(&bin).unwrap();
    let gh = r#"#!/bin/sh
if [ "$1 $2" = "issue view" ]; then
  printf '%s\n' '{"number":1,"title":"Fixture issue","state":"OPEN","body":"Fixture body","url":"https://github.com/owner/repo/issues/1","comments":[{"author":{"login":"fixture"},"body":"Previous comment","url":"https://github.com/owner/repo/issues/1#issuecomment-42"}]}'
  exit 0
fi
exit 91
"#;
    for (name, script) in [("gh", gh), ("pwsh", "#!/bin/sh\nexit 91\n")] {
        let shim = bin.join(name);
        std::fs::write(&shim, script).unwrap();
        std::fs::set_permissions(shim, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    let base = std::env::var_os("PATH").expect("fixture runner PATH");
    let path =
        std::env::join_paths(std::iter::once(bin).chain(std::env::split_paths(&base))).unwrap();
    vec![
        set_test_env("PATH", path.to_str().unwrap()),
        set_test_env("GH_TOKEN", ""),
        set_test_env("GH_ENTERPRISE_TOKEN", ""),
    ]
}

async fn replay_call(
    stream: &mut tokio::net::TcpStream,
    channel: u16,
    corr: u64,
    tool: &str,
    args: Value,
    pi: bool,
    reject: Option<u64>,
) -> (Vec<Value>, Frame) {
    let body = json!({"name":tool, "arguments":args, "preset":"head", "edit_slot_survives":true, "call_key":format!("fixture-{corr}")});
    let frame = Frame::build(
        FrameType::Request,
        Flags::new(false, Priority::Interactive, false),
        channel,
        1,
        corr,
        serde_json::to_vec(&body).unwrap(),
    )
    .unwrap();
    send_frame(stream, frame).await;
    let mut asks = Vec::new();
    loop {
        let frame = read_frame_timeout(stream, tool).await;
        if frame.header.ty != FrameType::Request {
            assert_eq!(frame.header.corr, corr);
            return (asks, frame);
        }
        assert_eq!(frame.header.channel, channel);
        let question: Value = serde_json::from_slice(&frame.body).unwrap();
        assert_eq!(question["method"], "elicitation/create");
        let p = &question["params"];
        let wire = &p["_meta"][META];
        assert_eq!(wire["in_reply_to"], corr);
        // Check the new preview on the wire even when Pi auto-allows the ordinary
        // question. The frozen recordings still check the original host fields.
        let shows_diff = wire["metadata"]["surface"] == "hashline"
            || wire["metadata"].get("checkpoint").is_some()
            || (tool == "safety" && args["op"] == "undo");
        if shows_diff {
            assert_eq!(wire["exception"], false);
            assert!(Path::new(wire["metadata"]["filepath"].as_str().unwrap()).ends_with("hello.ts"));
            let diff = wire["metadata"]["diff"]
                .as_str()
                .expect("file-change preview");
            assert!(diff.contains("hello.ts"), "{diff}");
            if wire["metadata"]["surface"] == "hashline" {
                assert!(diff.contains("+export const greeting = 'world';"), "{diff}");
            } else if args["op"] == "undo" {
                assert!(
                    diff.contains("-export const greeting = 'previous';"),
                    "{diff}"
                );
                assert!(diff.contains("+export const greeting = 'hello';"), "{diff}");
            } else {
                assert!(diff.contains("other.txt"), "{diff}");
            }
        }
        let shows = !pi || wire["exception"] == true;
        if pi && shows {
            asks.push(json!({"title":wire["title"], "message":p["message"]}));
        } else if shows {
            let mut projected = json!({"permission":wire["permission"], "patterns":wire["patterns"], "always":wire["always"], "metadata":wire["metadata"]});
            if shows_diff {
                let metadata = projected["metadata"].as_object_mut().unwrap();
                metadata.remove("diff");
                if args["op"] != "undo" || args["path"].is_null() {
                    metadata.remove("filepath");
                }
            }
            if let Some(about) = wire.get("about") {
                projected["about"] = about.clone();
            }
            asks.push(projected);
        }
        let result = if shows && Some(asks.len() as u64) == reject {
            answer("decline", "rejected", "deny")
        } else {
            answer("accept", "allowed", "allow")
        };
        send_bash_elicitation_reply(stream, channel, frame.header.corr, result).await;
    }
}

fn replay(app: &'static str, test_name: &'static str) {
    run_subc_bridge_production_test_with_dispatch(
        test_name,
        Duration::from_secs(120),
        move |input| async move {
            let user_config = input.user_config_path.clone();
            let FakeDaemonSession {
                mut stream, root1, ..
            } = open_fake_daemon_session(input).await;
            let _fakes = install_fakes(&root1);
            let scratch = crate::test_helpers::cargo_manifest_dir().join("../../target/scratch");
            std::fs::create_dir_all(&scratch).unwrap();
            // Temporary paths have no undo snapshots. Put the replay projects
            // under the workspace so history uses the normal persistence path.
            let projects = tempfile::tempdir_in(scratch.canonicalize().unwrap()).unwrap();
            let pi = app == "pi";
            let mut differences = Vec::new();
            for (index, vector) in fixtures(app).into_iter().enumerate() {
                let name = vector["name"].as_str().unwrap();
                let channel = 100 + index as u16;
                let corr = 1000 + index as u64 * 8;
                let fixture = projects.path().join(name);
                let root = fixture.join("project");
                let outside = fixture.join("outside");
                seed(&root, &outside);
                if name.starts_with("github-") {
                    let status = std::process::Command::new("git")
                        .arg("-C")
                        .arg(&root)
                        .args([
                            "remote",
                            "add",
                            "origin",
                            "https://github.com/owner/repo.git",
                        ])
                        .status()
                        .unwrap();
                    assert!(status.success());
                }
                let setting = vector["settings"]["outside_project"].as_str().unwrap();
                let settings = json!({
                    "file_access":{"outside_project":setting},
                    "sandbox":{"read_deny":[outside.join("closed")]},
                    "github":{"read":true,"write":true,"shim":false},
                    "edit_mode":vector["settings"]["edit_mode"],
                    "disabled_tools":[],
                });
                std::fs::write(&user_config, serde_json::to_vec(&settings).unwrap()).unwrap();
                bind_personal(&mut stream, &root, channel, corr, app).await;
                if name == "hashline" {
                    request_head_catalog(&mut stream, channel, corr + 3).await;
                    let (_, read) = replay_call(
                        &mut stream,
                        channel,
                        corr + 4,
                        "read",
                        json!({"path":"hello.ts"}),
                        pi,
                        None,
                    )
                    .await;
                    assert!(!tool_result_is_error(&read), "{}", tool_result_text(&read));
                }
                let setup = match vector["setup"].as_str() {
                    Some("undo" | "purge") => Some((
                        "write",
                        json!({
                            "path": if name == "purge" { "src/hello.ts" } else { "hello.ts" },
                            "content": "export const greeting = 'previous';\n",
                        }),
                    )),
                    Some("checkpoint") => Some((
                        "safety",
                        json!({"op":"checkpoint","name":"before","files":["hello.ts","other.txt"]}),
                    )),
                    _ => None,
                };
                if let Some((tool, args)) = setup {
                    let (_, result) =
                        replay_call(&mut stream, channel, corr + 1, tool, args, pi, None).await;
                    assert!(
                        !tool_result_is_error(&result),
                        "{app}/{name} setup: {}",
                        tool_result_text(&result)
                    );
                }
                let tool = match vector["tool"].as_str().unwrap() {
                    "apply_patch" => "patch",
                    "ast_grep_search" => "ast_search",
                    "ast_grep_replace" => "ast_replace",
                    name => name.strip_prefix("aft_").unwrap_or(name),
                };
                let mut args = vector["args"].clone();
                if tool == "bash_write" {
                    // The installed-plugin fixture supplies both `taskId` and
                    // `task_id`. The personal `bash_write` schema takes `taskId`.
                    args.as_object_mut().unwrap().remove("task_id");
                }
                if name == "hashline" {
                    let bytes = std::fs::read(root.join("hello.ts")).unwrap();
                    let tag = aft::hashline::scan::whole_file_tag(&bytes);
                    args["patch"] = json!(format!("*** Begin Patch\n[hello.ts#{tag}]\nPUT 1:\n+export const greeting = 'world';\n*** End Patch"));
                }
                substitute(&mut args, FIXTURE_OUTSIDE, outside.to_str().unwrap());
                substitute(&mut args, FIXTURE_ROOT, root.to_str().unwrap());
                let reject = vector["reject"].as_u64();
                let (asks, result) =
                    replay_call(&mut stream, channel, corr + 2, tool, args, pi, reject).await;
                if name == "hashline" && tool_result_is_error(&result) {
                    differences.push(format!(
                        "{app}/{name}: the guarded edit failed: {}",
                        tool_result_text(&result)
                    ));
                }
                let mut actual = json!(asks);
                substitute(&mut actual, root.to_str().unwrap(), FIXTURE_ROOT);
                substitute(&mut actual, outside.to_str().unwrap(), FIXTURE_OUTSIDE);
                let expected = if name == "closed" {
                    // The installed OpenCode plugin can ask its ordinary
                    // read question before the engine refuses access to a path
                    // listed in the sandbox's read-deny configuration.
                    json!([])
                } else {
                    let mut expected = vector["questions"].clone();
                    // The recorded fixture was in an ordinary workspace.
                    // A replay workspace under a system folder (for example
                    // /private/var on a macOS build host) can offer only the
                    // file, not the wildcard for its containing directory.
                    if !pi
                        && matches!(name, "outside-ask" | "outside-no-second")
                        && aft_base::path_identity::directory_is_system_tree(&outside)
                    {
                        let file = json!([format!("{FIXTURE_OUTSIDE}/note.txt")]);
                        expected[1]["patterns"] = file.clone();
                        expected[1]["always"] = file;
                    }
                    expected
                };
                if actual != expected {
                    differences.push(format!(
                        "{app}/{name}: expected {}, got {actual}; result: {}",
                        vector["questions"],
                        String::from_utf8_lossy(&result.body)
                    ));
                }
                if reject.is_some() && !tool_result_is_error(&result) {
                    differences.push(format!(
                        "{app}/{name}: rejecting the question did not produce an error"
                    ));
                }
                if pi
                    && reject.is_some()
                    && vector["refused"]
                        .as_str()
                        .is_some_and(|text| !tool_result_text(&result).contains(text))
                {
                    differences.push(format!(
                        "{app}/{name}: expected refusal {}, got {}",
                        vector["refused"],
                        tool_result_text(&result)
                    ));
                }
            }
            send_connection_goodbye(&mut stream).await;
            assert!(differences.is_empty(), "{}", differences.join("\n"));
        },
        |_, _, _| {},
        dispatch,
    );
}

#[test]
fn personal_trial_opencode_plugin_vectors() {
    replay("opencode", "personal_trial_opencode_plugin_vectors");
}

#[test]
fn personal_trial_pi_plugin_vectors() {
    replay("pi", "personal_trial_pi_plugin_vectors");
}
