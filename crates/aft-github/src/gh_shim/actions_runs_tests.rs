use std::io::Cursor;

use super::super::plexus_contract_judge::{judge, load_vectors, ContractExpect};
use super::super::v22_tests::{args, binding, rung, EnvGuard};
use super::*;

const PLATFORMS: [&str; 3] = ["macos", "linux", "windows"];

fn built_in() -> Manifest {
    command_list::from_snapshot(&command_list::snapshot()).unwrap()
}

/// Read a command as the bot's on every system the list names.
fn read(raw: &[&str], stdin: &str) -> Result<GovernedRequest, CanonicalizeError> {
    let manifest = built_in();
    let argv = args(raw);
    let mut found = None;
    for platform in PLATFORMS {
        let Classification::Governed { tuple, canonical } = classify(&argv, &manifest, platform)
        else {
            panic!("{raw:?} is not the bot's on {platform}");
        };
        found = Some((tuple, canonical));
    }
    let (tuple, canonical) = found.unwrap();
    let version = manifest.manifest_version;
    let mut stdin = Cursor::new(stdin);
    if is_api_tuple(&tuple) {
        canonicalize_governed_api_from(&argv, &tuple, &canonical, version, &mut stdin)
    } else {
        canonicalize_governed_from(&argv, &tuple, &canonical, version, &mut stdin)
    }
}

/// The request as sent, without the fields that differ between two runs.
fn wire(raw: &[&str], stdin: &str) -> Value {
    let request = read(raw, stdin).unwrap_or_else(|error| panic!("{raw:?}: {error}"));
    without_run_fields(&governed_wire_request(&rung(), "alfonso-aft", request))
}

fn without_run_fields(request: &Value) -> Value {
    let mut request = request.clone();
    for field in ["manifest_version", "metadata", "rung_as_of_unix_secs"] {
        request.as_object_mut().unwrap().remove(field).unwrap();
    }
    request
}

fn refusal(raw: &[&str], stdin: &str) -> String {
    match read(raw, stdin) {
        Ok(request) => panic!("{raw:?} was read as {request:?}"),
        Err(error) => {
            assert_eq!(error.code, RefusalCode::Unclassified, "{raw:?}");
            error.text
        }
    }
}

fn samples() -> Vec<Value> {
    let document: Value = serde_json::from_str(include_str!(
        "../../fixtures/test-vectors/plexus-bot-request-runs-v1/samples.json"
    ))
    .unwrap();
    document["samples"].as_array().unwrap().clone()
}

/// Every accepted sample from the command line to the request, as the command,
/// with a URL, and as the raw endpoint.
#[test]
fn command_lines_give_exactly_the_accepted_sample_requests() {
    let rows: &[(&str, &[&str], &str)] = &[
        (
            "run-cancel",
            &["run", "cancel", "123", "-R", "org/repo"],
            "",
        ),
        (
            "run-cancel",
            &["run", "cancel", "--force=false", "123", "--repo=org/repo"],
            "",
        ),
        (
            "run-cancel",
            &[
                "run",
                "cancel",
                "https://github.com/org/repo/actions/runs/123",
            ],
            "",
        ),
        (
            "run-cancel",
            &[
                "run",
                "cancel",
                "https://github.com/Org/Repo/actions/runs/123/attempts/2?pr=7",
                "--repo",
                "org/repo",
            ],
            "",
        ),
        (
            "run-cancel",
            &[
                "api",
                "-X",
                "POST",
                "repos/org/repo/actions/runs/123/cancel",
            ],
            "",
        ),
        (
            "workflow-run",
            &[
                "workflow", "run", "ci.yml", "--ref", "main", "-f", "os=linux", "-R", "org/repo",
            ],
            "",
        ),
        (
            "workflow-run",
            &[
                "workflow",
                "run",
                "-rmain",
                "--field=os=linux",
                "ci.yml",
                "-R",
                "org/repo",
            ],
            "",
        ),
        (
            "workflow-run",
            &[
                "workflow",
                "run",
                "ci.yml",
                "--ref=main",
                "--json",
                "-R",
                "org/repo",
            ],
            "{\r\n  \"os\": \"linux\"\r\n}\r\n",
        ),
        (
            "workflow-run",
            &[
                "api",
                "-X",
                "POST",
                "repos/org/repo/actions/workflows/ci.yml/dispatches",
                "-f",
                "ref=main",
                "-f",
                "inputs[os]=linux",
            ],
            "",
        ),
        (
            "workflow-run",
            &[
                "api",
                "--method=POST",
                "/repos/org/repo/actions/workflows/ci.yml/dispatches",
                "--input",
                "-",
            ],
            "{\r\n  \"ref\": \"main\",\r\n  \"inputs\": {\"os\": \"linux\"}\r\n}\r\n",
        ),
        (
            "workflow-run-without-run-named",
            &[
                "workflow",
                "run",
                "42",
                "-r",
                "refs/tags/v1.2.3",
                "-R",
                "org/repo",
            ],
            "",
        ),
        (
            "workflow-run-without-run-named",
            &[
                "workflow",
                "run",
                "42",
                "-r",
                "refs/tags/v1.2.3",
                "--json",
                "-R",
                "org/repo",
            ],
            "",
        ),
        (
            "workflow-run-without-run-named",
            &[
                "api",
                "repos/org/repo/actions/workflows/42/dispatches",
                "-f",
                "ref=refs/tags/v1.2.3",
            ],
            "",
        ),
        ("run-rerun", &["run", "rerun", "123", "-R", "org/repo"], ""),
        (
            "run-rerun",
            &[
                "run",
                "rerun",
                "https://github.com/org/repo/actions/runs/123/job/456",
                "--failed=false",
            ],
            "",
        ),
        (
            "run-rerun",
            &["api", "-X", "POST", "repos/org/repo/actions/runs/123/rerun"],
            "",
        ),
        (
            "run-rerun",
            &[
                "api",
                "repos/org/repo/actions/runs/123/rerun",
                "-F",
                "enable_debug_logging=false",
            ],
            "",
        ),
        (
            "run-rerun-debug",
            &["run", "rerun", "123", "--debug", "-R", "org/repo"],
            "",
        ),
        (
            "run-rerun-debug",
            &["run", "rerun", "-d", "123", "-R", "org/repo"],
            "",
        ),
        (
            "run-rerun-debug",
            &[
                "api",
                "repos/org/repo/actions/runs/123/rerun",
                "-F",
                "enable_debug_logging=true",
            ],
            "",
        ),
        (
            "run-rerun-failed",
            &["run", "rerun", "123", "--failed", "-R", "org/repo"],
            "",
        ),
        (
            "run-rerun-failed",
            &[
                "api",
                "-X",
                "POST",
                "repos/org/repo/actions/runs/123/rerun-failed-jobs",
            ],
            "",
        ),
        (
            "run-rerun-failed-debug",
            &[
                "run", "rerun", "123", "--failed", "--debug", "-R", "org/repo",
            ],
            "",
        ),
        (
            "run-rerun-failed-debug",
            &[
                "api",
                "repos/org/repo/actions/runs/123/rerun-failed-jobs",
                "-F",
                "enable_debug_logging=true",
            ],
            "",
        ),
        (
            "run-rerun-job",
            &["run", "rerun", "--job", "456", "-R", "org/repo"],
            "",
        ),
        (
            "run-rerun-job",
            &["run", "rerun", "123", "--job=456", "-R", "org/repo"],
            "",
        ),
        (
            "run-rerun-job",
            &[
                "run",
                "rerun",
                "https://github.com/org/repo/actions/runs/123",
                "-j456",
            ],
            "",
        ),
        (
            "run-rerun-job",
            &["api", "-X", "POST", "repos/org/repo/actions/jobs/456/rerun"],
            "",
        ),
        (
            "run-rerun-job-debug",
            &["run", "rerun", "-j", "456", "-d", "-R", "org/repo"],
            "",
        ),
        (
            "run-rerun-job-debug",
            &[
                "api",
                "repos/org/repo/actions/jobs/456/rerun",
                "-F",
                "enable_debug_logging=true",
            ],
            "",
        ),
        (
            "run-cancel-force",
            &["run", "cancel", "123", "--force", "-R", "org/repo"],
            "",
        ),
        (
            "run-cancel-force",
            &[
                "api",
                "-X",
                "POST",
                "repos/org/repo/actions/runs/123/force-cancel",
            ],
            "",
        ),
    ];
    let samples = samples();
    for (name, raw, stdin) in rows {
        let sample = samples
            .iter()
            .find(|sample| sample["name"] == *name)
            .unwrap();
        assert_eq!(
            wire(raw, stdin),
            without_run_fields(&sample["request"]),
            "{raw:?}"
        );
    }
    for sample in &samples {
        let own = TUPLES.contains(&sample["request"]["action"].as_str().unwrap());
        if own && sample["reply"]["result"]["status"] == "completed" {
            let name = sample["name"].as_str().unwrap();
            assert!(rows.iter().any(|row| row.0 == name), "{name} has no row");
        }
    }
}

/// What a vector refuses must not be sent. Where a command line can ask for it,
/// the shim says no itself.
#[test]
fn forms_that_service_connections_refuses_are_never_sent() {
    let dispatches = "repos/org/repo/actions/workflows/ci.yml/dispatches";
    let long_file = format!("{}.yml", "a".repeat(252));
    let long_ref = "a".repeat(256);
    let input: Vec<String> = (0..26).map(|n| format!("input-{n:02}=x")).collect();
    let mut many = vec!["workflow", "run", "ci.yml", "--ref", "main"];
    many.extend(input.iter().flat_map(|field| ["-f", field.as_str()]));
    let large = format!("a={}", "x".repeat(65_535));

    let no_file = |name: &str| {
        format!("{name:?}: not the file name of a workflow, such as ci.yml, or its number")
    };
    let no_ref =
        |name: &str| format!("{name:?}: not the name of a branch or tag in the target repository");
    let no_run = |name: &str| {
        format!(
            "{name}: not a number or https://github.com/<owner>/<repo>/actions/runs/<number> URL"
        )
    };
    let no_default = "workflow run through the shim requires --ref: the shim cannot look up the repository's default branch, so it does not guess one";
    let limit = "a workflow takes at most 25 inputs, with at most 65,535 bytes of names and values together";
    let positional = "target positional form is undeclared";
    let _lock = crate::test_env::process_env_lock();
    let _repo = EnvGuard::set("GH_REPO", Some("org/repo"));
    let workflow = |name: &str| {
        let name = name.to_string();
        move |rest: &[&str]| {
            let mut raw = vec!["workflow", "run", name.as_str()];
            raw.extend(rest);
            refusal(&raw, "")
        }
    };
    for (raw, expected) in [
        (vec!["run", "cancel"], positional.to_string()),
        (vec!["run", "cancel", "1", "2"], positional.to_string()),
        (vec!["run", "cancel", "0"], no_run("0")),
        (vec!["run", "cancel", "ci"], no_run("ci")),
        (
            vec!["run", "cancel", "https://github.com/org/repo/pull/7"],
            no_run("https://github.com/org/repo/pull/7"),
        ),
        (
            vec!["run", "cancel", "--job", "456"],
            "undeclared flag --job".into(),
        ),
        (
            vec!["run", "cancel", "123", "--force=perhaps"],
            "undeclared flag --force=perhaps".into(),
        ),
        (
            vec![
                "run",
                "cancel",
                "https://github.com/org/other/actions/runs/123",
                "-R",
                "org/repo",
            ],
            "the workflow run URL names org/other but --repo names org/repo".into(),
        ),
        (
            vec![
                "api",
                "-X",
                "POST",
                "repos/org/repo/actions/runs/123/cancel",
                "-F",
                "force=true",
            ],
            "the governed run cancel takes no payload".into(),
        ),
        (
            vec!["api", "-X", "POST", "repos/org/repo/actions/runs/0/cancel"],
            API_TARGETS.into(),
        ),
        (vec!["run", "rerun"], positional.into()),
        (vec!["run", "rerun", "--failed"], positional.into()),
        (vec!["run", "rerun", "0"], no_run("0")),
        (
            vec!["run", "rerun", "--job", "build"],
            "--job \"build\": not the number of a job".into(),
        ),
        (
            vec!["run", "rerun", "-j", "1", "-j", "2"],
            "--job may be provided only once".into(),
        ),
        (
            vec!["run", "rerun", "--job", "456", "--failed"],
            "undeclared flag --failed".into(),
        ),
        (
            vec!["run", "rerun", "123", "--attempt", "2"],
            "undeclared flag --attempt".into(),
        ),
        (
            vec!["api", "repos/org/repo/actions/runs/123/rerun", "-F", "attempt=2"],
            "attempt is not declared; the governed rerun admits only enable_debug_logging".into(),
        ),
        (
            vec![
                "api",
                "repos/org/repo/actions/runs/123/rerun",
                "-f",
                "enable_debug_logging=true",
            ],
            "the governed rerun needs enable_debug_logging as true or false; use --field, not --raw-field".into(),
        ),
        (vec!["workflow", "run"], positional.into()),
        (vec!["workflow", "run", "--ref", "main"], positional.into()),
        (vec!["workflow", "run", "ci.yml"], no_default.into()),
        (vec!["workflow", "run", "ci.yml", "--ref", ""], no_default.into()),
        (
            vec!["workflow", "run", "ci.yml", "--ref", "a", "-r", "b"],
            "--ref may be provided only once".into(),
        ),
        (
            vec!["workflow", "run", "ci.yml", "--ref", "main", "--web"],
            "undeclared flag --web".into(),
        ),
        (
            vec!["workflow", "run", "ci.yml", "--ref", "main", "-f", "os"],
            "-f takes name=value".into(),
        ),
        (many, limit.into()),
        (
            vec!["workflow", "run", "ci.yml", "--ref", "main", "-f", &large],
            limit.into(),
        ),
        (
            vec!["api", dispatches, "-f", "inputs[os]=linux"],
            "the governed workflow dispatch requires a ref".into(),
        ),
        (
            vec!["api", dispatches, "-f", "ref=main", "-F", "return_run_details=true"],
            "return_run_details is not declared; the governed workflow dispatch admits only ref, inputs".into(),
        ),
        (
            vec!["api", dispatches, "-f", "ref=main", "-F", "inputs[debug]=true"],
            "the governed workflow dispatch needs debug as a string".into(),
        ),
        (
            vec![
                "api",
                "-X",
                "POST",
                "repos/org/repo/actions/workflows/dir%2Fci.yml/dispatches",
                "-f",
                "ref=main",
            ],
            no_file("dir/ci.yml"),
        ),
    ] {
        assert_eq!(refusal(&raw, ""), expected, "{raw:?}");
    }
    for name in [
        "dir/ci.yml",
        "dir\\ci.yml",
        "..ci.yml",
        "ci\n.yml",
        "",
        "0",
        "Release build",
        long_file.as_str(),
    ] {
        assert_eq!(workflow(name)(&["--ref", "main"]), no_file(name));
    }
    for name in ["other:main", "ma\tin", long_ref.as_str()] {
        assert_eq!(workflow("ci.yml")(&["--ref", name]), no_ref(name));
    }
    let json = ["workflow", "run", "ci.yml", "--ref", "main", "--json"];
    for (stdin, expected) in [
        ("{\"debug\": true}", "workflow run needs debug as a string"),
        ("[\"linux\"]", "workflow run payload must be a JSON object"),
    ] {
        assert_eq!(refusal(&json, stdin), expected);
    }
    assert!(refusal(&json, "os=linux").starts_with("workflow run payload is not JSON: "));
    let both = [&json[..], &["-f", "os=linux"]].concat();
    assert_eq!(
        refusal(&both, "{}"),
        "only one of STDIN or -f/-F can be passed"
    );
}

/// No other endpoint passes for one of those in the list.
#[test]
fn only_the_listed_endpoints_are_the_bots() {
    let manifest = built_in();
    for (method, path) in [
        ("POST", "repos/org/repo/actions/runs/123/x/cancel"),
        ("POST", "repos/org/repo/actions/jobs/123/cancel"),
        (
            "POST",
            "repos/org/repo/actions/workflows/a/b.yml/dispatches",
        ),
        ("PUT", "repos/org/repo/actions/runs/123/cancel"),
        ("POST", "repos/org/repo/dispatches"),
        ("POST", "repos/org/repo/actions/runs/123/rerun.json"),
        ("POST", "repos/org/repo/actions/runs/123/attempts/2/rerun"),
    ] {
        let argv = args(&["api", "-X", method, path]);
        for platform in PLATFORMS {
            assert!(
                matches!(
                    classify(&argv, &manifest, platform),
                    Classification::Unclassified
                ),
                "{method} {path}"
            );
        }
    }
}

/// `gh` applies the raw fields first and reads a file only for the others.
#[test]
fn inputs_follow_the_order_and_the_files_of_gh() {
    let _lock = crate::test_env::process_env_lock();
    let _repo = EnvGuard::set("GH_REPO", Some("org/repo"));
    let directory = tempfile::tempdir().unwrap();
    let file = directory.path().join("notes.txt");
    fs::write(&file, "one\r\ntwo\r\n").unwrap();
    let from_file = format!("notes=@{}", file.display());
    let request = read(
        &[
            "workflow", "run", "ci.yml", "--ref", "main", "-F", "os=last", "-f", "os=first", "-f",
            "at=@name", "-F", &from_file, "-F", "piped=@-", "-F", "number=5", "-f", "empty=",
        ],
        "from stdin",
    )
    .unwrap();
    assert_eq!(
        request.body["inputs"],
        json!({
            "os": "last",
            "at": "@name",
            "notes": "one\r\ntwo\r\n",
            "piped": "from stdin",
            "number": "5",
            "empty": "",
        })
    );
    assert_eq!(
        refusal(
            &["workflow", "run", "ci.yml", "--ref", "main", "-F", "a=@-", "-F", "b=@-"],
            "x"
        ),
        "b: --field @- may read stdin only once on a governed write"
    );
}

/// Every vector for these commands judges alike before and after the shim: an
/// accepted one can be written as a command line, and what the shim builds is
/// accepted.
#[test]
fn the_accepted_vectors_can_be_written_as_command_lines() {
    let mut seen = 0;
    for vector in load_vectors() {
        let request = &vector.request;
        let own = TUPLES.contains(&request["action"].as_str().unwrap_or_default());
        if !own || vector.expect != ContractExpect::Accepted {
            continue;
        }
        seen += 1;
        let target = |value: &Value| {
            value
                .as_str()
                .map_or_else(|| value.to_string(), str::to_string)
        };
        let action = request["action"].as_str().unwrap();
        let mut raw: Vec<String> = action.split(' ').map(str::to_string).collect();
        if action == DISPATCH {
            raw.extend([
                target(&request["target"]["workflow"]),
                "--ref".into(),
                target(&request["body"]["ref"]),
            ]);
            for (name, value) in request["body"]["inputs"].as_object().into_iter().flatten() {
                raw.extend(["-f".into(), format!("{name}={}", target(value))]);
            }
        } else {
            match request["target"].get("job_id") {
                Some(job) => raw.push(format!("--job={job}")),
                None => raw.push(target(&request["target"]["run_id"])),
            }
            for name in request["body"].as_object().into_iter().flatten() {
                raw.push(format!("--{}", name.0));
            }
        }
        let mut raw: Vec<&str> = raw.iter().map(String::as_str).collect();
        raw.extend(["-R", "org/repo"]);
        assert_eq!(
            wire(&raw, ""),
            without_run_fields(request),
            "{}",
            vector.name
        );
        assert!(judge(request).is_ok());
    }
    assert_eq!(seen, 8);
}

/// Earlier signed lists have these commands as administration. That stays, and
/// a row for the bot counts only from the version that reviewed it.
#[test]
fn a_signed_list_gives_the_commands_to_the_bot_only_from_its_version_on() {
    let cancel = args(&["run", "cancel", "123"]);
    let endpoint = args(&[
        "api",
        "-X",
        "POST",
        "repos/org/repo/actions/runs/123/cancel",
    ]);
    let mut list = built_in();
    list.manifest_version = VERSION - 1;
    for argv in [&cancel, &endpoint] {
        assert!(matches!(
            classify(argv, &list, "linux"),
            Classification::Unclassified
        ));
    }
    let signed = v23_tests::manifest();
    for version in [23, VERSION - 1, VERSION] {
        let mut signed = signed.clone();
        signed.manifest_version = version;
        assert!(matches!(
            classify(&cancel, &signed, "linux"),
            Classification::Admin { tuple } if tuple == CANCEL
        ));
    }
}

/// With the bypass the commands run under the person's login, as they did when
/// only the person had them. That includes what a bot can't ask for.
#[test]
fn the_operator_bypass_keeps_running_the_commands_as_the_person() {
    let _lock = crate::test_env::process_env_lock();
    let _bypass = EnvGuard::set("GH_SHIM_BYPASS", Some("operator"));
    let manifest = built_in();
    let run = |argv: &[OsString], paths: &StatePaths| {
        let (_capture, lines) = capture_refusals_for_test();
        let mut native = false;
        let status = dispatch_r3(
            argv,
            classify(argv, &manifest, "linux"),
            &manifest,
            paths,
            &rung(),
            &binding(),
            1_700_000_000,
            |forwarded| {
                assert_eq!(forwarded, argv);
                native = true;
                73
            },
        );
        let lines = lines.lock().unwrap().clone();
        (status, native, lines)
    };
    for (raw, command) in [
        (vec!["run", "cancel", "123"], CANCEL),
        (vec!["run", "cancel", "123", "--force"], CANCEL),
        (vec!["run", "rerun", "123", "--failed"], RERUN),
        (vec!["workflow", "run", "Release build"], DISPATCH),
    ] {
        let directory = tempfile::tempdir().unwrap();
        let paths = StatePaths::from_root(directory.path().to_path_buf());
        assert_eq!(run(&args(&raw), &paths), (73, true, Vec::new()), "{raw:?}");
        let audit = read_bypass_audit(&paths).0.unwrap();
        assert_eq!(audit.len(), 1);
        assert_eq!(audit[0]["tuple"], command);
    }
    for path in [
        "repos/cortexkit/aft/actions/runs/123/cancel",
        "repos/cortexkit/aft/actions/jobs/456/rerun",
        "repos/cortexkit/aft/actions/workflows/ci.yml/dispatches",
    ] {
        let directory = tempfile::tempdir().unwrap();
        let paths = StatePaths::from_root(directory.path().to_path_buf());
        let argv = args(&["api", "-X", "POST", path]);
        let (status, native, lines) = run(&argv, &paths);
        assert_eq!((status, native), (REFUSAL_EXIT_STATUS, false));
        let text = command_list::texts::undeclared(&argv, &manifest);
        assert_eq!(lines, [format!("gh-shim: gh_shim_unclassified: {text}")]);
        assert!(!paths.bypass_audit.exists());
    }
}

#[test]
fn success_prints_what_gh_prints() {
    let accepted = json!({"accepted": true});
    let started = json!({
        "accepted": true,
        "html_url": "https://github.com/org/repo/actions/runs/789",
        "run_id": 789,
    });
    let cancel = json!({"action": "run cancel", "target": {"run_id": 123}});
    let file = json!({
        "action": "workflow run",
        "target": {"workflow": "ci.yml"},
        "body": {"ref": "main"},
    });
    let number = json!({
        "action": "workflow run",
        "target": {"workflow": 42},
        "body": {"ref": "main"},
    });
    for terminal in [false, true] {
        assert_eq!(
            confirmation(&accepted, &cancel, terminal).unwrap(),
            "✓ Request to cancel workflow 123 submitted.\n"
        );
        for result in [json!({}), json!({"accepted": false}), json!({"url": "x"})] {
            assert_eq!(confirmation(&result, &cancel, terminal), None);
        }
        let other = json!({"action": "pr edit"});
        assert_eq!(confirmation(&accepted, &other, terminal), None);
    }
    for (request, line) in [
        (
            json!({"action": "run rerun", "target": {"run_id": 123}}),
            "✓ Requested rerun of run 123\n",
        ),
        (
            json!({
                "action": "run rerun",
                "target": {"run_id": 123},
                "body": {"failed": true, "debug": true},
            }),
            "✓ Requested rerun (failed jobs) of run 123 with debug logging enabled\n",
        ),
        (
            json!({"action": "run rerun", "target": {"job_id": 456}}),
            "✓ Requested rerun of job 456\n",
        ),
    ] {
        assert_eq!(confirmation(&accepted, &request, true).unwrap(), line);
        assert_eq!(confirmation(&accepted, &request, false).unwrap(), "");
    }
    let forced = json!({
        "action": "run cancel",
        "target": {"run_id": 123},
        "body": {"force": true},
    });
    assert_eq!(
        confirmation(&accepted, &forced, false).unwrap(),
        "✓ Request to force cancel workflow 123 submitted.\n"
    );
    assert_eq!(confirmation(&accepted, &file, false).unwrap(), "");
    assert_eq!(
        confirmation(&started, &file, false).unwrap(),
        "https://github.com/org/repo/actions/runs/789\n"
    );
    assert_eq!(
        confirmation(&started, &file, true).unwrap(),
        "✓ Created workflow_dispatch event for ci.yml at main\nhttps://github.com/org/repo/actions/runs/789\n\nTo see the created workflow run, try: gh run view 789\nTo see runs for this workflow, try: gh run list --workflow=\"ci.yml\"\n"
    );
    assert_eq!(
        confirmation(&accepted, &number, true).unwrap(),
        "✓ Created workflow_dispatch event for 42 at main\n\nTo see runs for this workflow, try: gh run list --workflow=\"42\"\n"
    );
}
