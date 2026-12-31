//! Preview or remove the managed FastEmbed cache without starting AFT.

use std::collections::{BTreeMap, HashSet};
use std::ffi::OsString;
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use aft_base::config::expand_cache_dir_path;
use aft_base::config_resolve::{RawCacheDir, RawStorage};
use serde::{Deserialize, Serialize};

mod managed_dirs;

const COMMAND: &str = "cache clean-local-model";
const PARTS: [&str; 3] = ["model", "runtime", "vectors"];
const CACHE_PARTS: [&str; 2] = ["model", "vectors"];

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
    let mut configured = Vec::new();
    for path in settings {
        let reason = match read_settings(&path) {
            Ok(Some(settings)) if settings.uses_fastembed() => {
                format!("FastEmbed is configured in {}", path.display())
            }
            Ok(settings) => {
                if let Some(RawCacheDir::Dir { path: raw }) = settings
                    .and_then(|settings| settings.storage)
                    .and_then(|storage| storage.cache_dir)
                {
                    configured.push((path, raw));
                }
                continue;
            }
            Err(error) => format!("could not read settings at {}: {error}", path.display()),
        };
        for part in PARTS {
            report.keep(part, reason.clone());
        }
        return report;
    }

    let mut visited = HashSet::new();
    clean_root(
        storage,
        RootKind::Storage,
        ort_override,
        yes,
        &mut visited,
        &mut report,
    );
    let home = std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from);
    for (source, raw) in configured {
        match expand_cache_dir_path(&raw, home.as_deref()) {
            Ok(path) => clean_root(
                &path.join("aft"),
                RootKind::SeparateCache,
                ort_override,
                yes,
                &mut visited,
                &mut report,
            ),
            Err(error) => {
                let reason = format!("{}: {error}", source.display());
                for part in CACHE_PARTS {
                    report.keep(part, reason.clone());
                }
            }
        }
    }
    report
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum RootKind {
    Storage,
    SeparateCache,
}

fn clean_root(
    root: &Path,
    kind: RootKind,
    ort_override: Option<&Path>,
    yes: bool,
    visited: &mut HashSet<PathBuf>,
    report: &mut Report,
) {
    let parts: &[_] = match kind {
        RootKind::Storage => &PARTS,
        RootKind::SeparateCache => &CACHE_PARTS,
    };
    let metadata = match managed_dirs::directory(root) {
        Ok(Some(meta)) => meta,
        Ok(None) => {
            if kind == RootKind::SeparateCache && visited.insert(root.to_path_buf()) {
                let reason = format!("cache folder {} isn't there now", root.display());
                for &part in parts {
                    report.keep(part, reason.clone());
                }
            }
            return;
        }
        Err(error) => {
            for &part in parts {
                report.fail(part, error.to_string());
            }
            return;
        }
    };
    let identity = match std::fs::canonicalize(root) {
        Ok(path) => path,
        Err(error) => {
            for &part in parts {
                report.fail(part, format!("{}: {error}", root.display()));
            }
            return;
        }
    };
    if !visited.insert(identity) {
        return;
    }
    managed_dirs::clean_model(root, &metadata, ort_override, yes, report);
    // Both installers download ONNX Runtime under durable storage, even when
    // the local model and index store are on a separate cache volume.
    if kind == RootKind::Storage {
        managed_dirs::clean_runtime(root, &metadata, ort_override, yes, report);
    }
    let vectors = aft_index::data_layer::checkout::clean_local_vectors(root, yes);
    if vectors.bytes > 0 {
        report.remove("vectors", vectors.bytes);
    }
    for reason in vectors.kept {
        report.fail("vectors", format!("{}: {reason}", root.display()));
    }
    if root.join(aft_index::document_plane::DIRECTORY).is_dir() {
        report.keep(
            "vectors",
            "Document vectors use the Local AI Engine or your provider.".into(),
        );
    }
}

#[derive(Deserialize)]
struct Semantic {
    backend: Option<String>,
}

#[derive(Deserialize)]
struct HarnessSettings {
    semantic: Option<Semantic>,
}

#[derive(Deserialize)]
struct Settings {
    semantic: Option<Semantic>,
    harnesses: Option<BTreeMap<String, HarnessSettings>>,
    // Only the user file's top level can select a storage-wide cache folder.
    storage: Option<RawStorage>,
}

impl Settings {
    fn uses_fastembed(&self) -> bool {
        let local = |semantic: &Option<Semantic>| {
            semantic
                .as_ref()
                .and_then(|semantic| semantic.backend.as_deref())
                == Some("fastembed")
        };
        local(&self.semantic)
            || self
                .harnesses
                .as_ref()
                .is_some_and(|harnesses| harnesses.values().any(|harness| local(&harness.semantic)))
    }
}

fn read_settings(path: &Path) -> io::Result<Option<Settings>> {
    match std::fs::symlink_metadata(path) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
        Ok(_) => {}
    }
    if !std::fs::metadata(path)?.is_file() {
        return Err(io::Error::other("not a regular file"));
    }
    let file = aft_base::config::open_config_file(path)?;
    let doc = aft_base::subc_config::read_bounded_config(file, 1024 * 1024)?;
    Ok(Some(serde_json::from_str(&aft_base::jsonc::strip_jsonc(
        &doc,
    ))?))
}
