use super::{hash_mtime, hash_path, Probe};
use crate::lsp::tsconfig_membership::{
    extends_candidates, has_wildcard, parse_tsconfig_source, MAX_EXTENDS_DEPTH,
};
use aft_base::path_identity::normalize_path;
use std::collections::HashSet;
use std::fs::{self, Metadata};
use std::io::{ErrorKind, Read};
use std::path::{Path, PathBuf};

impl Probe {
    pub(super) fn explicit_config_inputs(
        &mut self,
        hasher: &mut blake3::Hasher,
        config: &Path,
        boundary: &Path,
    ) -> Option<()> {
        let boundary = normalize_path(boundary);
        let (config, metadata) = self.local_file_input(hasher, config, &boundary)??;
        let types = self.config_tree(hasher, &config, &metadata, &boundary, &mut HashSet::new())?;
        // TypeScript resolves automatic type directives from the consuming config,
        // including types inherited from a config in a different directory.
        self.type_inputs(hasher, types, config.parent()?, &boundary)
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
        let source = self.read_config(config, metadata)?;
        hasher.update(blake3::hash(source.as_bytes()).as_bytes());
        let fields = parse_tsconfig_source(&source).ok()?;
        let origin = config.parent()?;

        let mut inherited_types = None;
        for parent in fields.extends {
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

        for file in fields.files.into_iter().flatten() {
            self.check_deadline()?;
            let file = file.trim().replace('\\', "/");
            if !file.is_empty() && !has_wildcard(&file) {
                let _ = self.local_file_input(hasher, &origin.join(file), boundary)?;
            }
        }
        for file in fields.include.into_iter().flatten() {
            self.check_deadline()?;
            let file = file.trim().replace('\\', "/");
            // Extensionless include entries name directory trees, not files.
            if !has_wildcard(&file) && Path::new(&file).extension().is_some() {
                let _ = self.local_file_input(hasher, &origin.join(file), boundary)?;
            }
        }
        parents.remove(config);
        Some(fields.types.or(inherited_types))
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
            let declaration_name = !file.contains('/')
                && [".d.ts", ".d.mts", ".d.cts"]
                    .iter()
                    .any(|suffix| file.ends_with(suffix));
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
        self.charge_metadata_op()?;
        let target = match fs::canonicalize(&path) {
            Ok(target) => normalize_path(&target),
            Err(error)
                if matches!(error.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) =>
            {
                hasher.update(&[0]);
                return Some(None);
            }
            Err(_) => return None,
        };
        if !target.starts_with(boundary) {
            return None;
        }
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

    fn read_config(&mut self, config: &Path, metadata: &Metadata) -> Option<String> {
        let limit = self.remaining_config_bytes;
        if metadata.len() > limit as u64 {
            return None;
        }
        self.charge_metadata_op()?;
        let file = crate::project_content::open(config).ok()?;
        let mut source = String::new();
        // A file can grow between metadata collection and the read.
        file.take(limit as u64 + 1)
            .read_to_string(&mut source)
            .ok()?;
        self.remaining_config_bytes = limit.checked_sub(source.len())?;
        self.check_deadline()?;
        Some(source)
    }
}

fn has_explicit_path(reference: &str) -> bool {
    Path::new(reference).is_absolute()
        || reference.starts_with("./")
        || reference.starts_with("../")
        || matches!(reference, "." | "..")
}
