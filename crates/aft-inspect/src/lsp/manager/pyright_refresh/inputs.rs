use aft_base::network_share::look;
use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};

use serde::Deserialize;

const MAX_ENTRIES: usize = 20_000;
const MAX_CONFIGS: usize = 16;
const MAX_WALK_TIME: Duration = Duration::from_millis(250);

#[derive(Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct ImportPaths {
    extends: Option<String>,
    extra_paths: Vec<String>,
    include: Vec<String>,
    execution_environments: Vec<ExecutionEnvironment>,
    stub_path: Option<String>,
    typeshed_path: Option<String>,
    venv_path: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ExecutionEnvironment {
    root: Option<String>,
    #[serde(default)]
    extra_paths: Vec<String>,
}

impl ImportPaths {
    fn roots(&self) -> impl Iterator<Item = &str> {
        self.extra_paths
            .iter()
            .chain(&self.include)
            .chain(self.stub_path.iter())
            .chain(self.typeshed_path.iter())
            .chain(self.venv_path.iter())
            .chain(
                self.execution_environments
                    .iter()
                    .flat_map(|env| env.root.iter().chain(&env.extra_paths)),
            )
            .map(String::as_str)
    }
}

/// No snapshot means the input set could not be verified cheaply. The caller
/// must refresh instead of treating an incomplete walk as unchanged.
pub(super) fn snapshot(root: &Path, boundary: &Path, deadline: Instant) -> Option<blake3::Hash> {
    if crate::data_layer::read_fence::active() {
        return None;
    }
    let deadline = deadline.min(Instant::now() + MAX_WALK_TIME);
    let device = crate::walk_boundary::DeviceBoundary::for_root(boundary).ok()?;
    let mut walk = Walk {
        boundary,
        device,
        deadline,
        remaining: MAX_ENTRIES,
        files: BTreeMap::new(),
        visited: HashSet::new(),
    };
    let mut roots = vec![root.to_path_buf()];
    walk.config_roots(root, &mut roots)?;
    for path in roots {
        walk.tree(&path)?;
    }
    Some(walk.digest())
}

struct Walk<'a> {
    boundary: &'a Path,
    device: crate::walk_boundary::DeviceBoundary,
    deadline: Instant,
    remaining: usize,
    files: BTreeMap<PathBuf, (u64, SystemTime)>,
    visited: HashSet<PathBuf>,
}

impl Walk<'_> {
    fn charge(&mut self) -> Option<()> {
        if Instant::now() >= self.deadline {
            return None;
        }
        self.remaining = self.remaining.checked_sub(1)?;
        Some(())
    }

    fn record(&mut self, path: PathBuf, metadata: fs::Metadata) -> Option<()> {
        self.files
            .insert(path, (metadata.len(), metadata.modified().ok()?));
        Some(())
    }

    fn within_boundary(&self, path: &Path) -> bool {
        path.starts_with(self.boundary) && self.device.should_descend(path).unwrap_or(false)
    }

    fn config_roots(&mut self, root: &Path, roots: &mut Vec<PathBuf>) -> Option<()> {
        let json = root.join("pyrightconfig.json");
        let mut path = if look::exists(&json) {
            json
        } else {
            root.join("pyproject.toml")
        };
        if !look::exists(&path) {
            return Some(());
        }
        let mut seen = HashSet::new();
        for _ in 0..MAX_CONFIGS {
            self.charge()?;
            // Resolve for confinement but keep the spelling Pyright reads; it
            // resolves config-relative paths from that file's own directory.
            let identity = crate::path_identity::canonicalize_normalized(&path);
            if !self.within_boundary(&identity) || !seen.insert(identity) {
                return None;
            }
            let metadata = look::metadata(&path).ok()?;
            if !metadata.is_file() || metadata.len() > 1024 * 1024 {
                return None;
            }
            self.record(path.clone(), metadata)?;
            let text = crate::bounded_io::read_content_to_string(&path).ok()?;
            let parsed: ImportPaths = if path.extension().is_some_and(|ext| ext == "toml") {
                let doc = text.parse::<toml::Value>().ok()?;
                match doc.get("tool").and_then(|tool| tool.get("pyright")) {
                    Some(value) => value.clone().try_into().ok()?,
                    None => ImportPaths::default(),
                }
            } else {
                serde_json::from_str(&crate::jsonc::strip_jsonc(&text)).ok()?
            };
            let parent = path.parent()?;
            for entry in parsed.roots() {
                self.charge()?;
                // Include patterns can name files in sibling trees. Scan the
                // static directory prefix rather than expanding their globs.
                let mut prefix = parent.to_path_buf();
                for component in Path::new(entry).components() {
                    if component
                        .as_os_str()
                        .to_string_lossy()
                        .contains(['*', '?', '['])
                    {
                        break;
                    }
                    prefix.push(component);
                }
                roots.push(prefix);
            }
            let Some(extends) = parsed.extends else {
                return Some(());
            };
            path = parent.join(extends);
        }
        None
    }

    fn tree(&mut self, root: &Path) -> Option<()> {
        self.charge()?;
        let root = crate::path_identity::canonicalize_normalized(root);
        if !root.starts_with(self.boundary) {
            return None;
        }
        match look::metadata(&root) {
            Ok(metadata) if metadata.is_file() => return self.record(root, metadata),
            Ok(metadata) if metadata.is_dir() => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Some(()),
            _ => return None,
        }

        let mut pending = vec![root];
        while let Some(dir) = pending.pop() {
            if !self.visited.insert(dir.clone()) {
                continue;
            }
            if !self.within_boundary(&dir) {
                return None;
            }
            for entry in look::read_dir(dir).ok()? {
                self.charge()?;
                let entry = entry.ok()?;
                let path = entry.path();
                let kind = entry.file_type().ok()?;
                let name = entry.file_name();
                if matches!(name.to_str(), Some(".git" | ".jj" | "__pycache__")) {
                    continue;
                }
                let is_source = path
                    .extension()
                    .is_some_and(|ext| ext == "py" || ext == "pyi")
                    || matches!(name.to_str(), Some("py.typed" | "pyvenv.cfg"));
                if kind.is_symlink() {
                    // A directory link can add an import tree outside the walk.
                    if is_source || look::metadata(&path).ok()?.is_dir() {
                        return None;
                    }
                } else if kind.is_dir() {
                    pending.push(path);
                } else if is_source && kind.is_file() {
                    self.record(path, entry.metadata().ok()?)?;
                } else if path.extension().is_some_and(|ext| ext == "pth") {
                    // Site-package .pth files can introduce import roots the
                    // workspace config does not name.
                    return None;
                }
            }
        }
        Some(())
    }

    fn digest(self) -> blake3::Hash {
        let mut digest = blake3::Hasher::new();
        for (path, (len, modified)) in self.files {
            let path = path.as_os_str().as_encoded_bytes();
            let (sign, age) = match modified.duration_since(SystemTime::UNIX_EPOCH) {
                Ok(age) => (1, age),
                Err(error) => (0, error.duration()),
            };
            digest.update(&(path.len() as u64).to_le_bytes());
            digest.update(path);
            digest.update(&len.to_le_bytes());
            digest.update(&[sign]);
            digest.update(&age.as_nanos().to_le_bytes());
        }
        digest.finalize()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pyright_snapshot_tracks_execution_environment_imports_from_extended_config() {
        let temp = tempfile::tempdir().unwrap();
        let root = crate::path_identity::canonicalize_normalized(temp.path());
        let workspace = root.join("workspace");
        let shared = root.join("shared");
        fs::create_dir(&workspace).unwrap();
        fs::create_dir(&shared).unwrap();
        fs::write(
            workspace.join("pyproject.toml"),
            "[tool.pyright]\nextends = '../base.json'\n",
        )
        .unwrap();
        fs::write(
            root.join("base.json"),
            r#"{"executionEnvironments":[{"root":"workspace", "extraPaths":["shared"]}]}"#,
        )
        .unwrap();
        let dep = shared.join("dep.py");
        let read = || snapshot(&workspace, &root, Instant::now() + Duration::from_secs(2)).unwrap();
        let empty = read();
        fs::write(&dep, "value = 1\n").unwrap();
        let added = read();
        assert_ne!(empty, added);
        assert_eq!(added, read());
        fs::write(&dep, "value = 'changed'\n").unwrap();
        assert_ne!(added, read());
        fs::remove_file(dep).unwrap();
        assert_eq!(empty, read());
    }

    #[test]
    fn pyright_snapshot_does_not_certify_an_out_of_boundary_import_root() {
        let temp = tempfile::tempdir().unwrap();
        let workspace = crate::path_identity::canonicalize_normalized(temp.path());
        fs::write(
            workspace.join("pyrightconfig.json"),
            r#"{"extraPaths":[".."]}"#,
        )
        .unwrap();
        assert!(snapshot(
            &workspace,
            &workspace,
            Instant::now() + Duration::from_secs(2)
        )
        .is_none());
    }
}
