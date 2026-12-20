use super::{hash_mtime, hash_path, Probe};
use crate::lsp::tsconfig_membership::{
    extends_candidates, has_wildcard, parse_tsconfig_source, RawTsConfig, MAX_EXTENDS_DEPTH,
};
use aft_base::path_identity::normalize_path;
use std::collections::{HashMap, HashSet};
use std::ffi::OsString;
use std::fs::{self, Metadata};
use std::io::{ErrorKind, Read};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::SystemTime;

#[derive(Default)]
pub(super) struct ConfigInputs {
    configs: HashMap<PathBuf, ParsedConfig>,
    source_names: HashMap<PathBuf, HashMap<PathBuf, HashSet<OsString>>>,
}

impl ConfigInputs {
    pub(super) fn clear_source_listings(&mut self) {
        self.source_names.clear();
    }
}

#[derive(Clone)]
struct ParsedConfig {
    modified: SystemTime,
    len: u64,
    digest: blake3::Hash,
    fields: Arc<RawTsConfig>,
}

impl Probe {
    pub(super) fn explicit_config_inputs(
        &mut self,
        hasher: &mut blake3::Hasher,
        config: &Path,
        boundary: &Path,
    ) -> Option<()> {
        let (config, metadata) = self.local_file_input(hasher, config, boundary)??;
        let types = self.config_tree(hasher, &config, &metadata, boundary, &mut HashSet::new())?;
        // TypeScript resolves automatic type directives from the consuming config,
        // including types inherited from a config in a different directory.
        self.type_inputs(hasher, types, config.parent()?, boundary)
    }

    fn config_tree(
        &mut self,
        hasher: &mut blake3::Hasher,
        config: &Path,
        metadata: &Metadata,
        boundary: &Path,
        parents: &mut HashSet<PathBuf>,
    ) -> Option<Option<Vec<String>>> {
        if parents.len() > MAX_EXTENDS_DEPTH || !parents.insert(config.to_path_buf()) {
            return None;
        }
        let parsed = self.parsed_config(config, metadata)?;
        hasher.update(parsed.digest.as_bytes());
        let fields = &parsed.fields;
        let origin = config.parent()?;

        let mut inherited_types = None;
        for parent in &fields.extends {
            self.check_deadline()?;
            let parent = parent.trim().replace('\\', "/");
            if !has_explicit_path(&parent) {
                continue;
            }
            for candidate in extends_candidates(&origin.join(parent)) {
                if let Some((parent, metadata)) =
                    self.local_file_input(hasher, &candidate, boundary)?
                {
                    let types = self.config_tree(hasher, &parent, &metadata, boundary, parents)?;
                    if types.is_some() {
                        inherited_types = types;
                    }
                    break;
                }
            }
        }

        for file in fields.files.iter().flatten() {
            self.check_deadline()?;
            let file = file.trim().replace('\\', "/");
            if !file.is_empty() && !has_wildcard(&file) {
                self.literal_input(hasher, &origin.join(file), boundary)?;
            }
        }
        for file in fields.include.iter().flatten() {
            self.check_deadline()?;
            let file = file.trim().replace('\\', "/");
            // Extensionless include entries name directory trees, not files.
            if !has_wildcard(&file) && Path::new(&file).extension().is_some() {
                self.literal_input(hasher, &origin.join(file), boundary)?;
            }
        }
        parents.remove(config);
        Some(fields.types.clone().or(inherited_types))
    }

    fn type_inputs(
        &mut self,
        hasher: &mut blake3::Hasher,
        types: Option<Vec<String>>,
        origin: &Path,
        boundary: &Path,
    ) -> Option<()> {
        for file in types.into_iter().flatten() {
            self.check_deadline()?;
            let file = file.trim().replace('\\', "/");
            let declaration_name = !file.contains('/') && super::is_declaration_name(&file);
            if !has_wildcard(&file) && (has_explicit_path(&file) || declaration_name) {
                let path = origin.join(&file);
                let _ = self.local_file_input(hasher, &path, boundary)?;
                if path.extension().is_none() {
                    let _ =
                        self.local_file_input(hasher, &path.with_extension("d.ts"), boundary)?;
                }
            }
        }
        Some(())
    }

    fn literal_input(
        &mut self,
        hasher: &mut blake3::Hasher,
        path: &Path,
        boundary: &Path,
    ) -> Option<()> {
        let path = normalize_path(path);
        if !path.starts_with(boundary) || path == boundary {
            return Some(());
        }
        let name = path.file_name()?;
        if name.to_str().is_some_and(super::is_declaration_name) {
            let _ = self.local_file_input(hasher, &path, boundary)?;
            return Some(());
        }

        // tsserver watches ordinary sources. Only their absence is an extra
        // project input; one directory listing covers every source in it.
        let parent = path.parent()?;
        let present = match self
            .config_inputs
            .source_names
            .get(boundary)
            .and_then(|directories| directories.get(parent))
        {
            Some(names) => names.contains(name),
            None => {
                let names = self.source_names(parent, boundary)?;
                let present = names.contains(name);
                self.config_inputs
                    .source_names
                    .entry(boundary.to_path_buf())
                    .or_default()
                    .insert(parent.to_path_buf(), names);
                present
            }
        };
        if !present {
            hasher.update(b"missing source");
            hash_path(hasher, &path);
        }
        Some(())
    }

    fn source_names(&mut self, parent: &Path, boundary: &Path) -> Option<HashSet<OsString>> {
        let mut names = HashSet::new();
        let Some(target) = self.canonical_input(parent, boundary)? else {
            return Some(names);
        };
        self.charge_metadata_op()?;
        let mut entries = match fs::read_dir(target) {
            Ok(entries) => entries,
            Err(error) if is_absent(&error) => return Some(names),
            Err(_) => return None,
        };
        while let Some(entry) = self.next_entry(&mut entries)? {
            names.insert(entry.file_name());
        }
        Some(names)
    }

    fn canonical_input(&mut self, path: &Path, boundary: &Path) -> Option<Option<PathBuf>> {
        debug_assert!(path.starts_with(boundary));
        self.charge_metadata_op()?;
        let target = match fs::canonicalize(path) {
            Ok(target) => normalize_path(&target),
            Err(error) if is_absent(&error) => return Some(None),
            Err(_) => return None,
        };
        target.starts_with(boundary).then_some(Some(target))
    }

    /// Record absent paths as well as existing files. An error for an in-scope
    /// path is not a verified absence.
    fn local_file_input(
        &mut self,
        hasher: &mut blake3::Hasher,
        path: &Path,
        boundary: &Path,
    ) -> Option<Option<(PathBuf, Metadata)>> {
        let path = normalize_path(path);
        if !path.starts_with(boundary) {
            return Some(None);
        }
        hash_path(hasher, &path);
        let Some(target) = self.canonical_input(&path, boundary)? else {
            hasher.update(&[0]);
            return Some(None);
        };
        self.charge_metadata_op()?;
        let metadata = fs::symlink_metadata(&target).ok()?;
        if metadata.is_symlink() {
            return None;
        }
        if !metadata.is_file() {
            hasher.update(&[0]);
            return Some(None);
        }
        hasher.update(&[1]);
        hash_path(hasher, &target);
        hasher.update(&metadata.len().to_le_bytes());
        hash_mtime(hasher, metadata.modified().ok()?);
        Some(Some((target, metadata)))
    }

    fn parsed_config(&mut self, config: &Path, metadata: &Metadata) -> Option<ParsedConfig> {
        let modified = metadata.modified().ok()?;
        let len = metadata.len();
        if let Some(parsed) = self.config_inputs.configs.get(config) {
            if parsed.modified == modified && parsed.len == len {
                return Some(parsed.clone());
            }
        }
        let source = self.read_config(config, metadata)?;
        // TypeScript can accept syntax or encodings this JSONC parser cannot.
        // Track the raw bytes in that case, but do not infer referenced paths
        // from the unparsed config. All other inputs are still checked.
        let fields = std::str::from_utf8(&source)
            .ok()
            .and_then(|text| parse_tsconfig_source(text).ok())
            .unwrap_or_default();
        let parsed = ParsedConfig {
            modified,
            len,
            digest: blake3::hash(&source),
            fields: Arc::new(fields),
        };
        self.config_inputs
            .configs
            .insert(config.to_path_buf(), parsed.clone());
        Some(parsed)
    }

    fn read_config(&mut self, config: &Path, metadata: &Metadata) -> Option<Vec<u8>> {
        let limit = self.remaining_config_bytes;
        if metadata.len() > limit as u64 {
            return None;
        }
        self.charge_metadata_op()?;
        let file = crate::project_content::open(config).ok()?;
        let mut source = Vec::new();
        // A file can grow between metadata collection and the read.
        file.take(limit as u64 + 1).read_to_end(&mut source).ok()?;
        self.remaining_config_bytes = limit.checked_sub(source.len())?;
        self.check_deadline()?;
        Some(source)
    }
}

fn is_absent(error: &std::io::Error) -> bool {
    matches!(error.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory)
}

fn has_explicit_path(reference: &str) -> bool {
    Path::new(reference).is_absolute()
        || reference.starts_with("./")
        || reference.starts_with("../")
        || matches!(reference, "." | "..")
}
