//! The standalone doctor/v1 entry point. It does not initialize AFT.

mod config;
mod logs;

use std::cell::RefCell;
use std::ffi::{OsStr, OsString};
use std::io::{self, Write};
use std::path::PathBuf;
use std::process::ExitCode;

use aft_base::disk_full::{is_low_disk_space, volume_space};
use aft_base::pinned_dir::PinnedDir;
use cortexkit_doctor::module::{self, CheckError, FixOutcome, FixRefusal, PreflightError};
use cortexkit_doctor::{Evidence, EvidenceValue, Finding, FindingId, Fix, Severity};

const MANIFEST: &str = include_str!("../doctor-manifest.json");

pub fn run(args: &[OsString]) -> ExitCode {
    let code = run_module(args);
    if code == ExitCode::FAILURE {
        // The doctor library returns only an exit code for validation and output errors.
        let _ = writeln!(
            io::stderr().lock(),
            "aft doctor: could not validate the manifest or produce output"
        );
    }
    code
}

fn run_module(args: &[OsString]) -> ExitCode {
    let original = RefCell::new(None);
    let check = |_: cortexkit_doctor::Mode| {
        let mut findings = Vec::new();
        // Index pauses live in the daemon, not on disk. The human doctor can
        // ask the daemon about them; doctor/v1 must not connect to it.
        if let Some(home) = home("XDG_DATA_HOME") {
            let module = home
                .open_dir_at(OsStr::new("cortexkit"))
                .and_then(|dir| dir.open_dir_at(OsStr::new("aft")));
            findings.extend(disk_finding(module.as_ref().unwrap_or(&home)));
            if let Ok(module) = module {
                findings.extend(logs::finding(&module));
            }
        }
        if let Some(migration) = home("XDG_CONFIG_HOME").and_then(config::Migration::preview) {
            findings.push(config::finding());
            original.borrow_mut().get_or_insert(migration);
        }
        Ok::<_, CheckError>(findings)
    };
    let preflight = |_: &Finding| {
        original
            .borrow()
            .as_ref()
            .ok_or(PreflightError::Failed)?
            .preflight()
    };
    let fix = |_: Finding| {
        original.borrow_mut().take().map_or_else(
            || FixOutcome::refused(FixRefusal::PlanChanged),
            config::Migration::apply,
        )
    };

    #[cfg(all(feature = "test-hooks", debug_assertions))]
    if std::env::var_os("CORTEXKIT_DOCTOR_CONFORMANCE").as_deref() == Some(OsStr::new("1"))
        && std::env::var_os("CORTEXKIT_DOCTOR_TEST_PRESENCE").as_deref()
            == Some(OsStr::new("no_presence"))
    {
        let hooks = module::Hooks {
            presence: std::sync::Arc::new(|_, _| module::Outcome::NoPresence),
            ..module::Hooks::default()
        };
        return module::run_with(args, check, preflight, fix, MANIFEST, hooks);
    }
    module::run(args, check, preflight, fix, MANIFEST)
}

fn home(variable: &str) -> Option<PinnedDir> {
    let path = PathBuf::from(std::env::var_os(variable)?);
    // The runner supplies absolute homes. Do not fall back to HOME, the cwd,
    // or an AFT storage override, even when either supplied home is absent.
    path.is_absolute()
        .then(|| PinnedDir::open(&path).ok())
        .flatten()
}

fn disk_finding(dir: &PinnedDir) -> Option<Finding> {
    match volume_space(dir.path()) {
        Some(space) if is_low_disk_space(space) => Some(finding(
            "disk.low_space",
            Severity::Warning,
            "Free disk space is low.",
            [
                Evidence::new("free_bytes", EvidenceValue::Bytes(space.available)).ok(),
                Evidence::new("total_bytes", EvidenceValue::Bytes(space.capacity)).ok(),
            ]
            .into_iter()
            .flatten()
            .collect(),
        )),
        None => Some(finding(
            "disk.space_unavailable",
            Severity::Info,
            "Could not check free disk space.",
            Vec::new(),
        )),
        _ => None,
    }
}

fn finding(
    id: &str,
    severity: Severity,
    summary: impl Into<String>,
    evidence: Vec<Evidence>,
) -> Finding {
    Finding::new(
        FindingId::new(id).expect("valid built-in finding id"),
        severity,
        summary,
        evidence,
        Fix::none(false),
    )
    .expect("valid built-in finding")
}

#[cfg(test)]
mod tests {
    use super::MANIFEST;
    use cortexkit_doctor::Manifest;

    #[test]
    fn doctor_manifest_is_canonical() {
        let canonical = Manifest::decode(MANIFEST.as_bytes())
            .expect("valid doctor manifest")
            .to_canonical_bytes()
            .expect("serializable doctor manifest");
        assert_eq!(
            MANIFEST.as_bytes(),
            canonical.as_slice(),
            "doctor-manifest.json must use canonical bytes, including its final LF"
        );
    }
}
