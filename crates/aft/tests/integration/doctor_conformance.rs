use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::SystemTime;

use chrono::{DateTime, Utc};
use cortexkit_doctor::{CheckOutput, FindingId, FixClass};
use cortexkit_doctor_conformance::{Adapter, Outcome};

use crate::test_helpers::aft_binary;

const FIX_ID: &str = "config.retired_keys";

#[test]
fn cause_catalog_cli_is_offline_and_byte_exact() {
    let home = tempfile::tempdir().unwrap();
    let output = Command::new(aft_binary::source_binary())
        .env_clear()
        .env("XDG_DATA_HOME", home.path().join("data"))
        .env("XDG_CONFIG_HOME", home.path().join("config"))
        .current_dir(home.path())
        .arg("--causes")
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    assert!(output.stderr.is_empty(), "{output:?}");
    assert_eq!(output.stdout, include_bytes!("../../../../causes-aft.json"));
    assert!(home.path().read_dir().unwrap().next().is_none());
}

struct DoctorAdapter {
    fixable_id: FindingId,
    program: PathBuf,
}

impl Adapter for DoctorAdapter {
    fn program(&self) -> &Path {
        &self.program
    }

    fn seed(&mut self, data: &Path, config: &Path) -> io::Result<()> {
        seed(data, config)
    }

    fn fixable_id(&self) -> Option<&FindingId> {
        Some(&self.fixable_id)
    }

    fn non_prompting(&self) -> bool {
        true
    }
}

fn seed(data: &Path, config: &Path) -> io::Result<()> {
    let logs = data.join("cortexkit/aft/logs");
    fs::create_dir_all(&logs)?;
    fs::create_dir_all(config.join("cortexkit"))?;
    fs::write(
        config.join("cortexkit/aft.jsonc"),
        r#"{"tool_surface":"all"}"#,
    )?;
    let recent = DateTime::<Utc>::from(SystemTime::now()).format("%Y-%m-%dT%H:%M:%S%.3fZ");
    fs::write(
        logs.join("aft-123.log.1"),
        format!("2000-01-01T00:00:00Z [aft] WARN older example\n{recent} WARN  aft.lsp: example\n"),
    )?;
    fs::write(
        logs.join("aft-plugin.log"),
        format!("[{recent}] ERROR example\n[{recent}] INFO example\n"),
    )
}

#[test]
fn doctor_conformance_kit() {
    let mut adapter = DoctorAdapter {
        fixable_id: FindingId::new(FIX_ID).unwrap(),
        program: aft_binary::source_binary(),
    };
    let results = cortexkit_doctor_conformance::run(&mut adapter);
    let skipped: Vec<_> = results
        .iter()
        .filter_map(|rule| matches!(rule.outcome, Outcome::Skipped { .. }).then_some(rule.name))
        .collect();
    // The quick and full checks have the same findings, and the config repair
    // does not need to stop the daemon. It also sends no sentence and no progress
    // of its own. The other rules must run and pass.
    assert_eq!(
        skipped,
        [
            "fix.module_running",
            "fix.full_recheck",
            "fix.unasked_sentence",
            "fix.unasked_progress",
            "fix.progress_stderr_only",
        ],
        "{results:?}"
    );
    assert!(
        results
            .iter()
            .all(|rule| !matches!(rule.outcome, Outcome::Failed { .. })),
        "{results:?}"
    );
}

#[test]
fn doctor_conformance_documents_preserve_wire_framing_without_counting_logs() {
    let data = tempfile::tempdir().unwrap();
    let config_home = tempfile::tempdir().unwrap();
    seed(data.path(), config_home.path()).unwrap();
    let aft = aft_binary::source_binary();
    let run = |args: &[&str]| {
        Command::new(&aft)
            .env_clear()
            .env("XDG_DATA_HOME", data.path())
            .env("XDG_CONFIG_HOME", config_home.path())
            .args(args)
            .output()
            .unwrap()
    };

    let check = run(&["doctor", "check", "--json"]);
    assert!(check.status.success(), "{check:?}");
    assert_eq!(check.stdout.last(), Some(&b'\n'));
    assert!(!check.stdout[..check.stdout.len() - 1].contains(&b'\n'));
    let output = CheckOutput::decode(&check.stdout).unwrap();
    let findings = output.findings();
    let config = findings.iter().find(|f| f.id().as_str() == FIX_ID).unwrap();
    assert_eq!(config.fix().class(), FixClass::Risky);
    assert!(!config.fix().needs_stop());
    assert!(
        config.causes().is_empty(),
        "older readers do not negotiate causes"
    );
    assert_eq!(
        config.summary(),
        "AFT's settings file uses old setting names: tool_surface."
    );
    assert_eq!(
        config.fix().plan().unwrap().steps(),
        [
            "Save a copy of AFT's settings file first.",
            "Rename old setting names to their current names.",
            "Remove settings this AFT no longer supports.",
        ]
    );
    assert!(findings
        .iter()
        .all(|finding| !finding.id().as_str().starts_with("logs.")));

    let check_with_causes = Command::new(&aft)
        .env_clear()
        .env("XDG_DATA_HOME", data.path())
        .env("XDG_CONFIG_HOME", config_home.path())
        .env("CORTEXKIT_DOCTOR_READS", "causes/v1")
        .args(["doctor", "check", "--json"])
        .output()
        .unwrap();
    assert!(check_with_causes.status.success(), "{check_with_causes:?}");
    let translated = CheckOutput::decode(&check_with_causes.stdout).unwrap();
    let translated = translated
        .findings()
        .iter()
        .find(|f| f.id().as_str() == FIX_ID)
        .unwrap();
    assert_eq!(translated.summary(), config.summary());
    assert_eq!(
        translated.fix().plan().unwrap().steps(),
        config.fix().plan().unwrap().steps()
    );
    assert_eq!(translated.causes()[0].code, "settings_retired_keys");
    assert_eq!(
        translated.causes()[0].values["settings"],
        cortexkit_causes::Value::names(["tool_surface"], 1)
    );

    for args in [
        &["doctor", "check"][..],
        &["doctor", "check", "--json", "--version"][..],
        &["doctor", "fix", FIX_ID, "--digest", "invalid"][..],
    ] {
        let invalid = run(args);
        assert_eq!(invalid.status.code(), Some(2), "{invalid:?}");
        assert!(invalid.stdout.is_empty(), "{invalid:?}");
    }

    let manifest = run(&["doctor", "manifest"]);
    assert!(manifest.status.success(), "{manifest:?}");
    assert_eq!(
        manifest.stdout,
        include_bytes!("../../doctor-manifest.json")
    );
}

#[test]
fn doctor_conformance_reports_unwritable_stdout() {
    let file = tempfile::NamedTempFile::new().unwrap();
    let read_only = fs::File::open(file.path()).unwrap();
    let output = Command::new(aft_binary::source_binary())
        .args(["doctor", "manifest"])
        .stdout(Stdio::from(read_only))
        .output()
        .unwrap();

    assert_eq!(output.status.code(), Some(1), "{output:?}");
    // Where the system reports the failed write, its reason stands on a line above.
    assert!(
        output
            .stderr
            .ends_with(b"aft doctor: could not validate the manifest or produce output\n"),
        "{output:?}"
    );
}
