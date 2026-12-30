use std::collections::BTreeMap;
use std::path::Path;
use std::process::Command;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use cortexkit_doctor::{build_report, CheckOutput, ReportContext, ReportInput};
use regex::Regex;

use super::{generate, log_manifest_inputs, Manifest, MANIFEST};

fn legacy_log_calls(dir: &Path, pattern: &Regex) -> usize {
    std::fs::read_dir(dir)
        .unwrap_or_else(|error| panic!("read {}: {error}", dir.display()))
        .map(|entry| {
            let entry = entry.expect("read source entry");
            let path = entry.path();
            if entry.file_type().expect("read source entry type").is_dir() {
                legacy_log_calls(&path, pattern)
            } else if path.extension().is_some_and(|ext| ext == "rs") {
                let source = std::fs::read_to_string(&path)
                    .unwrap_or_else(|error| panic!("read {}: {error}", path.display()));
                // This is a conservative source scan, including tests in src.
                source
                    .lines()
                    .filter(|line| !line.trim_start().starts_with("//"))
                    .map(|line| pattern.find_iter(line).count())
                    .sum()
            } else {
                0
            }
        })
        .sum()
}

#[test]
fn doctor_log_skipped_calls_stay_within_pins() {
    let (_, crates, metadata) = log_manifest_inputs();
    let pattern = Regex::new(r"\b(?:slog_(?:trace|debug|info|warn|error|log)|log\s*::\s*(?:trace|debug|info|warn|error|log))\s*!").unwrap();
    let counts: BTreeMap<_, _> = crates
        .iter()
        .map(|dir| {
            let (_, skipped) = generate(dir, &metadata).expect("scan crate log calls");
            let name = dir.file_name().unwrap().to_string_lossy().into_owned();
            for diagnostic in &skipped {
                eprintln!("{name}: {diagnostic:?}");
            }
            (
                name,
                legacy_log_calls(&dir.join("src"), &pattern) + skipped.len(),
            )
        })
        .collect();
    let pins: BTreeMap<String, usize> =
        serde_json::from_str(include_str!("../../../doctor-log-pins.json"))
            .expect("decode skipped-log pins");
    let current = serde_json::to_string_pretty(&counts).unwrap();
    assert!(counts.iter().all(|(name, count)| pins.get(name).is_some_and(|pin| count <= pin)),
        "new unreportable log calls or missing crate pins; use tracing with a constant sentence and fields\nCurrent totals:\n{current}");
    assert_eq!(
        pins, counts,
        "lower any stale pins to the current totals:\n{current}"
    );
}

const CONNECTION_FILE: &str = "private connection file.json";
const PRIVATE_ERROR: &str = "private endpoint could not be contacted";

#[test]
fn doctor_log_report_includes_the_failure_but_not_its_private_values() {
    let temp = tempfile::tempdir().unwrap();
    // Logging owns a process-global subscriber and a background file writer.
    let output = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "doctor::tests::log_reports::emit_attach_failure",
            "--ignored",
            "--nocapture",
        ])
        .env("AFT_CACHE_DIR", temp.path())
        .env("RUST_LOG", "info")
        .output()
        .unwrap();
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(output.status.success(), "{stderr}");
    let log_dir = temp.path().join("aft").join("logs");
    let log_path = std::fs::read_dir(log_dir)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .find(|path| path.extension().is_some_and(|ext| ext == "log"))
        .expect("the logger wrote a durable file");
    let log = std::fs::read_to_string(log_path).unwrap();
    let line = log
        .lines()
        .find(|line| line.contains("subc attach failed"))
        .expect("the failure was logged");
    let parsed = cortexkit_log::parse_line(line).expect("valid shared log line");
    assert_eq!(parsed.module_id, "aft");
    assert!(parsed.body.contains(CONNECTION_FILE), "{line}");
    assert!(parsed.body.contains(PRIVATE_ERROR), "{line}");

    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_millis();
    let context = ReportContext::new(
        [1; 32],
        now.try_into().unwrap(),
        temp.path().join("data"),
        temp.path().join("config"),
        temp.path(),
    );
    let manifest = Manifest::decode(MANIFEST.as_bytes()).unwrap();
    let check = CheckOutput::new(Vec::new()).unwrap();
    let tails = [line];
    let input = ReportInput::new(
        manifest.module_id(),
        &manifest,
        "Attach failure",
        "",
        Ok(&check),
        16_384,
    )
    .with_log_tails(&tails);
    let report = String::from_utf8(build_report(&context, &input).unwrap()).unwrap();
    let decoded: serde_json::Value = serde_json::from_str(&report).unwrap();
    let entries = decoded["logs"].as_array().expect("report has a log list");
    let entry = entries
        .iter()
        .find(|entry| entry["text"] == "subc attach failed")
        .expect("failure matched an AFT manifest template");
    assert_eq!(entry["level"], "error");
    assert_eq!(entry["fields"]["code"], "connect");
    assert!(
        entry["fields"]["path"]
            .as_str()
            .is_some_and(|path| path.starts_with("temp/#")),
        "{entry}"
    );
    assert!(entry["fields"].get("error").is_none(), "{entry}");
    assert!(!report.contains(CONNECTION_FILE), "{report}");
    assert!(!report.contains(PRIVATE_ERROR), "{report}");
}

#[test]
#[ignore = "subprocess fixture for the problem-report test"]
fn emit_attach_failure() {
    let cache_dir = std::env::var_os("AFT_CACHE_DIR").expect("isolated log directory");
    aft::logging::init();
    crate::startup::log_subc_attach_failure(
        &Path::new(&cache_dir).join(CONNECTION_FILE),
        &aft::subc::SubcError::Connect {
            endpoint: "private endpoint".into(),
            source: std::io::Error::other(PRIVATE_ERROR),
        },
    );
    assert!(aft::logging::flush_durable_log(Duration::from_secs(5)));
}
