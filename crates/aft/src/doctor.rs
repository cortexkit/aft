//! The standalone doctor/v1 entry point. It does not initialize AFT.

mod causes;
mod config;
mod damaged_database;
mod plugins;
#[cfg(any(target_os = "linux", test))]
mod sandbox;
mod store;
#[cfg(any(windows, test))]
mod windows_sandbox;

use std::cell::RefCell;
use std::ffi::{OsStr, OsString};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use aft_base::disk_full::{is_low_disk_space, volume_space, VolumeSpace};
use aft_base::pinned_dir::PinnedDir;
use cortexkit_doctor::module::{self, CheckError, FixOutcome, FixRefusal, PreflightError};
use cortexkit_doctor::{
    redact_secrets, Evidence, EvidenceValue, Finding, FindingId, Fix, PathCategory, Severity,
};

const MANIFEST: &str = include_str!("../doctor-manifest.json");

pub(super) fn cause_list() -> cortexkit_causes::CauseList {
    aft::subc::cause_list().with_causes(causes::DEFINITIONS.iter().map(Into::into))
}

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
    let data_home = home_path("XDG_DATA_HOME");
    let config_home = home_path("XDG_CONFIG_HOME");
    let user_file = config_home.as_deref().map(config::selected_name);
    #[cfg(any(target_os = "linux", windows))]
    let user_path = config_home
        .as_deref()
        .zip(user_file)
        .map(|(home, name)| home.join("cortexkit").join(name));
    let check = |mode: cortexkit_doctor::Mode| {
        let mut findings = Vec::new();
        // Index pauses live in the daemon, not on disk. The human doctor can
        // ask the daemon about them; doctor/v1 must not connect to it.
        if let Some(home) = data_home
            .as_deref()
            .and_then(|path| PinnedDir::open(path).ok())
        {
            let module = home
                .open_dir_at(OsStr::new("cortexkit"))
                .and_then(|dir| dir.open_dir_at(OsStr::new("aft")));
            findings.extend(disk_finding(volume_space(
                module.as_ref().unwrap_or(&home).path(),
            )));
            if let Ok(module) = module {
                findings.extend(store::finding(&module));
                findings.extend(damaged_database::finding(module.path(), mode));
            }
        }
        if let Some((home, name)) = config_home
            .as_deref()
            .and_then(|path| PinnedDir::open(path).ok())
            .zip(user_file)
        {
            findings.extend(config::separate_settings_finding(home.path(), name));
            findings.extend(config::card_check_move_finding(&home, name));
            match config::Migration::preview(&home, name) {
                Ok(Some(migration)) => {
                    findings.push(migration.finding());
                    original.borrow_mut().get_or_insert(migration);
                }
                Err(unreadable) => findings.push(unreadable.finding()),
                Ok(None) => {}
            }
        }
        findings.extend(plugins::check());
        #[cfg(target_os = "linux")]
        findings.extend(sandbox::check(user_path.as_deref()));
        #[cfg(windows)]
        findings.extend(windows_sandbox::check(user_path.as_deref()));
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
            |migration| migration.apply(data_home.as_deref()),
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

fn home_path(variable: &str) -> Option<PathBuf> {
    let path = PathBuf::from(std::env::var_os(variable)?);
    // The runner supplies absolute homes. Do not fall back to HOME, the cwd,
    // or an AFT storage override, even when either supplied home is absent.
    path.is_absolute().then_some(path)
}

fn disk_finding(space: Option<VolumeSpace>) -> Option<Finding> {
    match space {
        Some(space) if is_low_disk_space(space) => Some(finding(
            "disk.low_space",
            Severity::Warning,
            format!(
                "Free disk space is low: {} free on the disk that holds AFT's data. If the disk fills, AFT pauses index updates. Free some space.",
                human_bytes(space.available),
            ),
            [
                Evidence::new("free_bytes", EvidenceValue::Bytes(space.available)).ok(),
                Evidence::new("total_bytes", EvidenceValue::Bytes(space.capacity)).ok(),
            ]
            .into_iter()
            .flatten()
            .collect(),
            aft::subc::low_disk_space(space.available),
        )),
        None => Some(finding(
            "disk.space_unavailable",
            Severity::Info,
            "Could not check free disk space.",
            Vec::new(),
            causes::make(causes::DISK_CHECK_UNAVAILABLE),
        )),
        _ => None,
    }
}

fn human_bytes(bytes: u64) -> String {
    for (unit, size) in [("GB", 1_000_000_000), ("MB", 1_000_000), ("kB", 1_000)] {
        if bytes >= size {
            return format!("{:.1} {unit}", bytes as f64 / size as f64);
        }
    }
    format!("{bytes} B")
}

fn path_evidence(name: &str, category: PathCategory, path: &Path) -> Option<Evidence> {
    Evidence::new(
        name,
        EvidenceValue::Path {
            category,
            path: path.to_string_lossy().into_owned(),
        },
    )
    .ok()
}

fn display_path(path: &Path, fallback: &str) -> String {
    let variable = if cfg!(windows) { "USERPROFILE" } else { "HOME" };
    display_path_from_home(path, home_path(variable).as_deref(), fallback)
}

fn display_path_from_home(path: &Path, home: Option<&Path>, fallback: &str) -> String {
    let relative = home.and_then(|home| path.strip_prefix(home).ok());
    match relative {
        Some(relative) => summary_text(&Path::new("~").join(relative).to_string_lossy()),
        None => fallback.to_owned(),
    }
}

fn summary_text(value: &str) -> String {
    let single_line = value.replace(char::is_control, " ");
    redact_secrets(&single_line).into_owned()
}

fn shorten(value: &str, budget: usize) -> String {
    if let Some((end, _)) = value.char_indices().nth(budget) {
        let last = value[..end]
            .char_indices()
            .next_back()
            .map_or(0, |(i, _)| i);
        format!("{}…", &value[..last])
    } else {
        value.to_owned()
    }
}

fn finding(
    id: &str,
    severity: Severity,
    summary: impl Into<String>,
    evidence: Vec<Evidence>,
    cause: cortexkit_causes::Cause,
) -> Finding {
    let finding = Finding::new(
        FindingId::new(id).expect("valid built-in finding id"),
        severity,
        summary,
        evidence,
        Fix::none(false),
    )
    .expect("valid built-in finding");
    causes::with(finding, cause)
}

#[cfg(test)]
mod tests {
    mod log_reports;

    use super::*;
    use cortexkit_doctor::Manifest;
    use cortexkit_log_manifest::{generate, generate_many, ManifestMetadata};

    const REGENERATE_LOG_MANIFEST: &str = "cargo test -p agent-file-tools --bin aft -- doctor::tests::regenerate_doctor_log_manifest --exact --ignored --nocapture";

    fn log_manifest_inputs() -> (PathBuf, Vec<PathBuf>, ManifestMetadata) {
        // Nextest supplies the remapped checkout as a runtime environment
        // variable; the build machine's absolute path may not exist here.
        let package =
            PathBuf::from(std::env::var_os("CARGO_MANIFEST_DIR").expect("Cargo package directory"));
        let mut crates: Vec<_> = std::fs::read_dir(package.parent().expect("crates directory"))
            .expect("read crates directory")
            .map(|entry| entry.expect("read crate entry").path())
            .filter(|path| {
                path.file_name()
                    .and_then(OsStr::to_str)
                    .is_some_and(|name| {
                        (name == "aft" || name.starts_with("aft-")) && name != "aft-fake-lsp"
                    })
                    && path.join("Cargo.toml").is_file()
            })
            .collect();
        crates.sort();
        let path = package.join("doctor-manifest.json");
        let current = Manifest::decode(&std::fs::read(&path).expect("read doctor manifest"))
            .expect("valid doctor manifest");
        let metadata = ManifestMetadata::new(
            current.module_id().clone(),
            current.repository(),
            current.logs().to_vec(),
        );
        (path, crates, metadata)
    }

    #[test]
    fn doctor_log_manifest_matches_the_sources() {
        let (path, crates, metadata) = log_manifest_inputs();
        let (manifest, _) = generate_many(&crates, &metadata).expect("generate the log manifest");
        assert!(
            std::fs::read(path).unwrap() == manifest.to_canonical_bytes().unwrap(),
            "doctor-manifest.json is out of date; regenerate it with: {REGENERATE_LOG_MANIFEST}"
        );
    }

    #[test]
    #[ignore = "rewrites doctor-manifest.json"]
    fn regenerate_doctor_log_manifest() {
        let (path, crates, metadata) = log_manifest_inputs();
        let (manifest, _) = generate_many(&crates, &metadata).expect("generate the log manifest");
        for crate_dir in &crates {
            let (_, skipped) = generate(crate_dir, &metadata).expect("scan crate log calls");
            println!(
                "{}: {} skipped log calls",
                crate_dir.file_name().unwrap().to_string_lossy(),
                skipped.len()
            );
        }
        println!("{} templates", manifest.templates().len());
        std::fs::write(path, manifest.to_canonical_bytes().unwrap()).expect("write log manifest");
    }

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

    #[test]
    fn doctor_disk_warns_below_either_threshold_and_reports_bytes() {
        let finding = disk_finding(Some(VolumeSpace {
            available: 1_400_000_000,
            capacity: 10_000_000_000,
        }))
        .unwrap();
        assert_eq!(finding.id().as_str(), "disk.low_space");
        assert_eq!(finding.severity(), Severity::Warning);
        let cause = &finding.causes()[0];
        assert_eq!(cause.code, "disk_almost_full");
        assert_eq!(
            cause.values["free"],
            cortexkit_causes::Value::size(1_400_000_000)
        );
        cause_list().allows(cause).unwrap();
        assert_eq!(finding.summary(), "Free disk space is low: 1.4 GB free on the disk that holds AFT's data. If the disk fills, AFT pauses index updates. Free some space.");
        assert_eq!(
            finding.evidence()[0].value(),
            &EvidenceValue::Bytes(1_400_000_000)
        );
        assert_eq!(
            finding.evidence()[1].value(),
            &EvidenceValue::Bytes(10_000_000_000)
        );
        assert!(disk_finding(Some(VolumeSpace {
            available: 3_000_000_000,
            capacity: 400_000_000_000
        }))
        .is_some());
        assert!(disk_finding(Some(VolumeSpace {
            available: 3_000_000_000,
            capacity: 300_000_000_000
        }))
        .is_none());
    }

    #[test]
    fn doctor_disk_space_unavailable_preserves_the_existing_finding() {
        let finding = disk_finding(None).unwrap();
        assert_eq!(finding.id().as_str(), "disk.space_unavailable");
        assert_eq!(finding.severity(), Severity::Info);
        assert_eq!(finding.summary(), "Could not check free disk space.");
        assert_eq!(finding.causes()[0].code, "disk_check_unavailable");
    }
}
