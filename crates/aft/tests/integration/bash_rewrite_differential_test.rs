#![cfg(unix)]

use std::ffi::OsStr;
use std::fs;
use std::path::Path;
use std::process::Command;
use std::time::{Duration, Instant};

use aft::bash_background::BgTaskStatus;
use aft::bash_rewrite::differential::{parse_corpus, AggregateFailures, CorpusRow};
use aft::bash_rewrite::dispatch::{DispatchRecord, DispatchRoute};
use aft::bash_rewrite::observation::{
    apply_presentation_normalizations, observation_from_aft_response, observation_from_process,
    observation_summary, reduce_observation,
};
use serde_json::{json, Value};

use crate::test_helpers::{user_config, AftProcess};

const CORPUS: &str = include_str!("../fixtures/bash_rewrite_diff/corpus.toml");
const CONTROLLED_PATH: &str = "/usr/bin:/bin:/usr/sbin:/sbin:/usr/local/bin:/opt/homebrew/bin";

#[test]
fn schema_and_branch_inventory_are_closed() {
    let corpus = parse_corpus(CORPUS).expect("bash rewrite corpus validates");
    assert_eq!(corpus.schema_version, 1);
    assert!(corpus.rows.iter().any(|row| row.route == "native"));
}

#[test]
fn branch_coverage_mutation_is_rejected() {
    let broken = CORPUS.replace("branch_ids = [\"grep.accept\"]", "branch_ids = []");
    let error = parse_corpus(&broken).expect_err("removing a branch row must fail");
    assert!(error.contains("grep.accept"), "coverage error: {error}");
}

#[test]
fn aggregate_failure_scratch_rows_are_reported_together() {
    let mut failures = AggregateFailures::default();
    failures.push("scratch-one", "first deliberate mismatch");
    failures.push("scratch-two", "second deliberate mismatch");
    let report = failures
        .finish()
        .expect_err("scratch failures must be visible");
    assert!(report.contains("scratch-one") && report.contains("scratch-two"));
}

#[test]
fn native_spawn_receipt_already_completed_still_needs_status() {
    let corpus = parse_corpus(CORPUS).expect("bash rewrite corpus validates");
    let row = corpus
        .rows
        .iter()
        .find(|row| row.id == "grep-decline-basic-regex-dialect-conflict")
        .expect("basic grep dialect conflict row");
    let project = tempfile::tempdir().unwrap();
    let storage = tempfile::tempdir().unwrap();
    row.materialize(project.path()).unwrap();
    let mut config = aft::config::Config {
        project_root: Some(project.path().to_path_buf()),
        storage_dir: Some(storage.path().to_path_buf()),
        experimental_bash_rewrite: true,
        ..Default::default()
    };
    config.sandbox.profile.head = aft::config::SandboxMode::Off;
    let ctx = aft_tools::tools_test_support::test_context(
        Box::new(aft::parser::TreeSitterProvider::new()),
        config,
    );
    let request = serde_json::from_value(json!({
        "id": row.id,
        "command": "bash",
        "params": { "command": row.command, "workdir": project.path(), "compressed": false },
    }))
    .unwrap();
    let receipt = aft_tools::tools_test_support::completed_spawn_for_test(request, &ctx);
    assert_eq!(receipt.data["status"], "completed", "{receipt:?}");
    assert!(receipt.data.get("output").is_none(), "{receipt:?}");
    assert!(receipt.data.get("exit_code").is_none(), "{receipt:?}");
    let response = complete_aft_response(serde_json::to_value(receipt).unwrap(), |task_id| {
        let request = serde_json::from_value(json!({
            "id": "completed-grep-status",
            "command": "bash_status",
            "params": { "task_id": task_id },
        }))
        .unwrap();
        serde_json::to_value(aft::commands::bash_status::handle(&request, &ctx)).unwrap()
    })
    .expect("retrieve the already-completed native task's result");
    let output = response["output"].as_str().expect("native grep output");
    assert_eq!(output.lines().collect::<Vec<_>>(), ["src/notes.txt:1:a+b"]);
    assert_eq!(response["exit_code"], 0);
}

#[test]
fn iterating_differential_harness_compares_every_available_row() {
    let corpus = parse_corpus(CORPUS).expect("bash rewrite corpus validates");
    let mut failures = AggregateFailures::default();
    let mut executed = 0;
    let mut skipped = 0;

    for row in &corpus.rows {
        if !row.platform.enabled_on_host() {
            skipped += 1;
            continue;
        }
        if !utility_available(row) {
            skipped += 1;
            continue;
        }
        executed += 1;
        if let Err(error) = run_row(row) {
            failures.push(
                &row.id,
                format!(
                    "command={:?}; workdir={:?}; manifest={:?}; basis={}; normalizations={:?}; expectations={:?}; env={{PATH:{:?}, LC_ALL:C, LANG:C, HOME:<empty folder>}}; {error}",
                    row.command,
                    row.workdir,
                    row.manifest,
                    row.basis,
                    row.normalizations,
                    row.expectations,
                    CONTROLLED_PATH,
                ),
            );
        }
    }

    assert!(executed > 0, "the differential corpus executed no rows");
    failures
        .finish()
        .unwrap_or_else(|report| panic!("{report}\nexecuted={executed} skipped={skipped}"));
}

fn utility_available(row: &CorpusRow) -> bool {
    let Some(utility) = row.command.split_whitespace().next() else {
        return false;
    };
    if matches!(utility, "printf" | "echo") {
        return true;
    }
    Command::new(utility)
        .arg("--version")
        .env("PATH", CONTROLLED_PATH)
        .output()
        .is_ok()
}

fn run_row(row: &CorpusRow) -> Result<(), String> {
    let oracle_root = tempfile::tempdir().map_err(|error| error.to_string())?;
    let aft_root = tempfile::tempdir().map_err(|error| error.to_string())?;
    // The home folder lies outside of the project. A search from above it would
    // leave out the folders that macOS guards, which the oracle doesn't do.
    let homes = tempfile::tempdir().map_err(|error| error.to_string())?;
    let oracle_home = homes.path().join("oracle");
    let aft_home = homes.path().join("aft");
    fs::create_dir_all(&oracle_home).map_err(|error| error.to_string())?;
    fs::create_dir_all(&aft_home).map_err(|error| error.to_string())?;
    row.materialize(oracle_root.path())?;
    row.materialize(aft_root.path())?;
    let oracle_before = aft::bash_rewrite::differential::manifest_for(oracle_root.path())?;
    let aft_before = aft::bash_rewrite::differential::manifest_for(aft_root.path())?;
    if oracle_before != aft_before {
        return Err("independent fixture manifests differ before execution".to_string());
    }

    let oracle = run_oracle(row, oracle_root.path(), &oracle_home)?;
    let route_file = tempfile::NamedTempFile::new().map_err(|error| error.to_string())?;
    let storage = tempfile::tempdir().map_err(|error| error.to_string())?;
    let mut aft = AftProcess::spawn_with_env(&[
        ("PATH", OsStr::new(CONTROLLED_PATH)),
        ("LC_ALL", OsStr::new("C")),
        ("LANG", OsStr::new("C")),
        ("HOME", aft_home.as_os_str()),
        (
            "AFT_BASH_REWRITE_ROUTE_RECORD",
            route_file.path().as_os_str(),
        ),
    ]);

    let mut config = json!({
        "bash": { "rewrite": true },
        "indexes": { "trigram": false, "semantic": false, "callgraph": false },
    });
    if row.hashline.is_some() {
        config["edit_mode"] = json!("hashline");
    }
    let mut configure = json!({
            "id": format!("{}-configure", row.id),
            "command": "configure",
            "harness": if row.hashline.is_some() { "opencode" } else { "runner" },
            "project_root": aft_root.path(),
            "storage_dir": storage.path(),
            "config": user_config(config),
    });
    if let Some(registered) = row.hashline {
        configure["edit_slot_survives"] = json!(registered);
    }
    let configured = aft.send(&configure.to_string());
    if configured["success"] != true {
        let _ = aft.shutdown();
        return Err(format!("configure failed: {configured}"));
    }

    let workdir = if row.workdir.is_empty() {
        aft_root.path().to_path_buf()
    } else {
        aft_root.path().join(&row.workdir)
    };
    let aft_response = run_aft(&mut aft, row, &workdir);
    let shutdown = aft.shutdown();
    if !shutdown.success() {
        return Err(format!("AFT shutdown failed: {shutdown:?}"));
    }
    let aft_response = aft_response?;
    let record = read_route_record(route_file.path())
        .map_err(|error| format!("{error}; configure={configured}; AFT response={aft_response}"))?;
    assert_route(row, &record)?;

    let aft_exit_code = if row.route.starts_with("rewritten:") {
        Some(0)
    } else {
        aft_response.get("exit_code").and_then(Value::as_i64)
    };
    let mut aft_observation =
        observation_from_aft_response(&aft_response, aft_root.path(), aft_exit_code);
    if row.hashline == Some(true) {
        aft_observation.raw_stdout = tagged_line_payload(row, &aft_response)?;
    }
    if row.mutating && !row.route.starts_with("native") {
        // The internal edit response is a tool presentation, not shell
        // stdout. Mutation rows compare the exact filesystem manifest below.
        aft_observation.raw_stdout.clear();
        aft_observation.structured.stdout.clear();
    }
    let basis = reduce_observation(
        &aft_observation,
        &row.basis,
        &row.normalizations
            .iter()
            .map(String::as_str)
            .collect::<Vec<_>>(),
    )?;
    let oracle_basis = reduce_observation(
        &oracle,
        &row.basis,
        &row.normalizations
            .iter()
            .map(String::as_str)
            .collect::<Vec<_>>(),
    )?;
    if basis != oracle_basis {
        return Err(format!(
            "basis {} differs\nAFT={basis}\nORACLE={oracle_basis}\nraw_aft={}\nraw_oracle={}",
            row.basis,
            observation_summary(&aft_observation),
            observation_summary(&oracle),
        ));
    }

    let oracle_after = aft::bash_rewrite::differential::manifest_for(oracle_root.path())?;
    let aft_after = aft::bash_rewrite::differential::manifest_for(aft_root.path())?;
    if row.mutating {
        if oracle_after != aft_after {
            return Err(format!(
                "mutating final manifests differ\nORACLE={oracle_after:?}\nAFT={aft_after:?}"
            ));
        }
    } else if oracle_after != oracle_before || aft_after != aft_before {
        return Err("read-only row changed its filesystem manifest".to_string());
    }
    Ok(())
}

fn tagged_line_payload(row: &CorpusRow, response: &Value) -> Result<Vec<u8>, String> {
    let tag = response["hashline_tag"]
        .as_str()
        .filter(|tag| !tag.is_empty())
        .ok_or_else(|| format!("missing Hashline tag: {response}"))?;
    let output = response["output"]
        .as_str()
        .ok_or_else(|| format!("missing output: {response}"))?;
    let output = apply_presentation_normalizations(output.as_bytes(), &["footer-removal"])?;
    let text = std::str::from_utf8(&output).map_err(|error| error.to_string())?;
    let mut lines = text.lines();
    let header = lines.next().unwrap_or_default();
    if !header.starts_with('[') || !header.ends_with(&format!("#{}]", tag.to_ascii_uppercase())) {
        return Err(format!(
            "Hashline tag does not match the output header: {response}"
        ));
    }
    let mut numbers = Vec::new();
    let mut payload = String::new();
    for line in lines {
        let (number, content) = line
            .split_once(':')
            .ok_or_else(|| format!("missing line number in {line:?}"))?;
        numbers.push(number.parse::<usize>().map_err(|error| error.to_string())?);
        payload.push_str(content);
        payload.push('\n');
    }
    if numbers != row.tagged_lines {
        return Err(format!(
            "expected tag line numbers {:?}, got {numbers:?}",
            row.tagged_lines
        ));
    }
    Ok(payload.into_bytes())
}

fn run_oracle(
    row: &CorpusRow,
    root: &Path,
    home: &Path,
) -> Result<aft::bash_rewrite::observation::Observation, String> {
    let output = Command::new("/bin/bash")
        .args(["--noprofile", "--norc", "-c", &row.command])
        .current_dir(root.join(&row.workdir))
        .env_clear()
        .env("PATH", CONTROLLED_PATH)
        .env("LC_ALL", "C")
        .env("LANG", "C")
        .env("HOME", home)
        .output()
        .map_err(|error| format!("oracle spawn failed: {error}"))?;
    Ok(observation_from_process(
        &output.stdout,
        &output.stderr,
        output.status.code().map(i64::from),
        root,
    ))
}

fn run_aft(aft: &mut AftProcess, row: &CorpusRow, workdir: &Path) -> Result<Value, String> {
    // The process and oracle use identical locale and home settings. Put those
    // deterministic test controls on the child environment instead of the
    // request: request-level env overrides intentionally require shell execution
    // and should not disable the rewrite routes this differential test covers.
    let response = aft.send(
        &json!({
            "id": row.id,
            "command": "bash",
            "params": {
                "command": row.command,
                "workdir": workdir,
                "compressed": false,
            },
        })
        .to_string(),
    );
    complete_aft_response(response, |task_id| {
        aft.send(
            &json!({
                "id": format!("{}-status", row.id),
                "command": "bash_status",
                "params": { "task_id": task_id },
            })
            .to_string(),
        )
    })
}

fn complete_aft_response(
    mut response: Value,
    mut query_status: impl FnMut(&str) -> Value,
) -> Result<Value, String> {
    if response["success"] != true {
        return Err(format!("bash request failed: {response}"));
    }
    // A native spawn receipt contains a task ID and status, not the result.
    // A fast process can already be terminal by the time the receipt is sent.
    let Some(task_id) = response.get("task_id") else {
        return Ok(response);
    };
    let task_id = task_id
        .as_str()
        .ok_or_else(|| format!("invalid task ID in bash response: {response}"))?
        .to_string();
    let started = Instant::now();
    loop {
        if started.elapsed() > Duration::from_secs(30) {
            return Err(format!("native task timed out: {response}"));
        }
        response = query_status(&task_id);
        if response["success"] != true {
            return Err(format!("bash_status request failed: {response}"));
        }
        let status: BgTaskStatus = serde_json::from_value(response["status"].clone())
            .map_err(|error| format!("invalid bash_status response: {error}: {response}"))?;
        if status.is_terminal() {
            let preview = response["output_preview"].as_str().ok_or_else(|| {
                format!("terminal bash_status response has no preview: {response}")
            })?;
            response["output"] = Value::String(preview.to_string());
            return Ok(response);
        }
    }
}

fn read_route_record(path: &Path) -> Result<DispatchRecord, String> {
    let content =
        fs::read_to_string(path).map_err(|error| format!("route record missing: {error}"))?;
    let records = content
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(serde_json::from_str::<DispatchRecord>)
        .collect::<Result<Vec<_>, _>>()
        .map_err(|error| format!("invalid route record: {error}"))?;
    if records.len() != 1 {
        return Err(format!(
            "expected exactly one route record, got {}",
            records.len()
        ));
    }
    Ok(records.into_iter().next().expect("one route record"))
}

fn assert_route(row: &CorpusRow, record: &DispatchRecord) -> Result<(), String> {
    if record.request_id != row.id {
        return Err(format!("route request ID is {}", record.request_id));
    }
    match (row.route.strip_prefix("rewritten:"), &record.route) {
        (
            Some(expected_rule),
            DispatchRoute::Rewritten {
                rule_id,
                branch_id,
                decision_class_id,
            },
        ) if expected_rule == rule_id
            && row.branch_ids.contains(branch_id)
            && row.decision_class.as_deref() == Some(decision_class_id.as_str()) =>
        {
            Ok(())
        }
        (None, DispatchRoute::Native { .. }) if row.route == "native" => Ok(()),
        _ => Err(format!(
            "declared route {} but observed {:?}",
            row.route, record.route
        )),
    }
}

#[test]
fn sandbox_locking_control_never_dispatches_rewrite() {
    use aft::bash_rewrite::dispatch::route_record;
    use aft::bash_rewrite::try_rewrite_for_request;
    use aft::config::{Config, SandboxConfig};
    use aft::context::AppContext;
    use aft::parser::TreeSitterProvider;
    use aft::sandbox_spawn::AuthenticatedPrincipal;

    let root = tempfile::tempdir().unwrap();
    fs::write(root.path().join("note.txt"), "note\n").unwrap();
    let ctx = AppContext::new(
        Box::new(TreeSitterProvider::new()),
        crate::context_storage::isolate(Config {
            project_root: Some(root.path().to_path_buf()),
            experimental_bash_rewrite: true,
            sandbox: SandboxConfig {
                profile: aft::config::SandboxRoles {
                    head: aft::config::SandboxMode::Strict,
                    ..Default::default()
                },
                ..SandboxConfig::default()
            },
            ..Config::default()
        }),
    )
    .with_test_checkpoint_store();
    assert!(try_rewrite_for_request(
        "cat note.txt",
        "sandbox-lock",
        None,
        &aft::host_tool_names::HostToolNames::default(),
        &ctx,
        &AuthenticatedPrincipal::FirstParty,
    )
    .is_none());
    assert!(matches!(
        route_record("sandbox-lock").unwrap().route,
        DispatchRoute::Native { role, .. } if role == "sandbox"
    ));
}
