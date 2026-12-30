//! Preview or remove the managed FastEmbed cache without starting AFT.

use std::ffi::OsString;
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

mod managed_dirs;

const COMMAND: &str = "cache clean-local-model";
const PARTS: [&str; 3] = ["model", "runtime", "vectors"];

#[derive(Serialize)]
struct Removal {
    what: &'static str,
    bytes: u64,
}

#[derive(Serialize)]
struct Kept {
    what: &'static str,
    reason: String,
}

#[derive(Default)]
struct Report {
    removals: Vec<Removal>,
    kept: Vec<Kept>,
    failed: bool,
}

impl Report {
    fn keep(&mut self, what: &'static str, reason: impl Into<String>) {
        self.kept.push(Kept {
            what,
            reason: reason.into(),
        });
    }

    fn fail(&mut self, what: &'static str, reason: impl Into<String>) {
        self.failed = true;
        self.keep(what, reason);
    }

    fn remove(&mut self, what: &'static str, bytes: u64) {
        if let Some(part) = self.removals.iter_mut().find(|part| part.what == what) {
            part.bytes += bytes;
        } else {
            self.removals.push(Removal { what, bytes });
        }
    }

    fn write(&self, out: &mut impl Write, yes: bool, json: bool) -> io::Result<()> {
        let total: u64 = self.removals.iter().map(|item| item.bytes).sum();
        if json {
            let key = if yes { "removed" } else { "would_remove" };
            let report =
                serde_json::json!({ key: self.removals, "kept": self.kept, "freed_bytes": total });
            return writeln!(out, "{report}");
        }
        let verb = if yes { "Removed" } else { "Would remove" };
        for item in &self.removals {
            writeln!(out, "{verb} {}: {} bytes", item.what, item.bytes)?;
        }
        for item in &self.kept {
            writeln!(out, "Kept {}: {}", item.what, item.reason)?;
        }
        let total_label = if yes { "Freed" } else { "Would free" };
        writeln!(out, "{total_label} {total} bytes")
    }
}

pub fn run(args: Vec<OsString>) -> i32 {
    let mut yes = false;
    let mut json = false;
    for arg in args {
        match arg.to_str() {
            Some("-h" | "--help") => {
                super::help::print_usage(COMMAND);
                return 0;
            }
            Some("--yes") if !yes => yes = true,
            Some("--json") if !json => json = true,
            _ => {
                eprintln!(
                    "Unexpected argument: {}. See aft {COMMAND} --help.",
                    arg.to_string_lossy()
                );
                return 2;
            }
        }
    }
    let storage = aft::bash_background::storage_dir(None);
    let ort_override = aft_base::environment::non_empty_os_var("ORT_DYLIB_PATH").map(PathBuf::from);
    let report = clean(
        &storage,
        aft_base::subc_config::user_config_paths_for_cache_cleanup(),
        ort_override.as_deref(),
        yes,
    );
    if let Err(error) = report.write(&mut io::stdout().lock(), yes, json) {
        eprintln!("Could not write the cleanup report: {error}");
        return 1;
    }
    i32::from(report.failed)
}

fn clean(
    storage: &Path,
    settings: impl IntoIterator<Item = PathBuf>,
    ort_override: Option<&Path>,
    yes: bool,
) -> Report {
    let mut report = Report::default();
    if let Some(reason) = settings
        .into_iter()
        .find_map(|path| match uses_fastembed(&path) {
            Ok(true) => Some(format!("FastEmbed is configured in {}", path.display())),
            Ok(false) => None,
            Err(error) => Some(format!(
                "could not read settings at {}: {error}",
                path.display()
            )),
        })
    {
        for part in PARTS {
            report.keep(part, reason.clone());
        }
        return report;
    }

    let storage_meta = match managed_dirs::directory(storage) {
        Ok(Some(meta)) => meta,
        Ok(None) => return report,
        Err(error) => {
            for part in PARTS {
                report.fail(part, error.to_string());
            }
            return report;
        }
    };
    managed_dirs::clean_model(storage, &storage_meta, ort_override, yes, &mut report);
    managed_dirs::clean_runtime(storage, &storage_meta, ort_override, yes, &mut report);
    let vectors = aft_index::data_layer::checkout::clean_local_vectors(storage, yes);
    if vectors.bytes > 0 {
        report.remove("vectors", vectors.bytes);
    }
    for reason in vectors.kept {
        report.fail("vectors", reason);
    }
    report
}

fn uses_fastembed(path: &Path) -> io::Result<bool> {
    #[derive(Deserialize)]
    struct Semantic {
        backend: Option<String>,
    }

    #[derive(Deserialize)]
    struct Settings {
        semantic: Option<Semantic>,
        harnesses: Option<std::collections::BTreeMap<String, Settings>>,
    }

    let local = |config: &Settings| {
        config
            .semantic
            .as_ref()
            .and_then(|semantic| semantic.backend.as_deref())
            == Some("fastembed")
    };
    match std::fs::symlink_metadata(path) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error),
        Ok(_) => {}
    }
    if !std::fs::metadata(path)?.is_file() {
        return Err(io::Error::other("not a regular file"));
    }
    let file = aft_base::config::open_config_file(path)?;
    let doc = aft_base::subc_config::read_bounded_config(file, 1024 * 1024)?;
    let settings: Settings = serde_json::from_str(&aft_base::jsonc::strip_jsonc(&doc))?;
    Ok(local(&settings)
        || settings
            .harnesses
            .as_ref()
            .is_some_and(|harnesses| harnesses.values().any(local)))
}
