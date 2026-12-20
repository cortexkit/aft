use std::path::{Path, PathBuf};

use cortexkit_project_identity::{EnumerateReply, Presence};
use serde::{Deserialize, Serialize};

use crate::agent_data::registry::{
    import_path, no_links, usable_for_copy, ExportPaths, PathDrop, PortablePath,
};
use crate::agent_data::ProjectRegistry;

// Copy path metadata is stored in restore guards, never in the door snapshot.
// The untagged portable variant preserves the old guard bytes and plan digests.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub(crate) enum CopyPath {
    Portable(PortablePath),
    Local(LocalPath),
}

impl From<PortablePath> for CopyPath {
    fn from(path: PortablePath) -> Self {
        Self::Portable(path)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct LocalPath {
    project_id: String,
    local_root: PathBuf,
    relative_path: String,
}

impl LocalPath {
    fn path(&self) -> Result<PathBuf, PathDrop> {
        no_links(&self.local_root, &self.relative_path)
    }
}

impl CopyPath {
    pub(crate) fn restore_path(&self, registry: &dyn ProjectRegistry) -> Result<PathBuf, String> {
        match self {
            Self::Portable(path) => import_path(path, &registry.enumerate()?),
            Self::Local(path) => {
                let reply = registry.resolve(&path.local_root)?;
                if reply.gone
                    || reply.project_id != path.project_id
                    || !matches!(&reply.root_records, Presence::Present(records) if records.iter().any(|record|
                        Path::new(&record.root) == path.local_root && usable_for_copy(record)))
                {
                    return Err(PathDrop::RootUnknown.reason().into());
                }
                path.path()
            }
        }
        .map_err(|drop| drop.reason().into())
    }
}

pub(in crate::agent_data) struct CopyPaths<'a> {
    registry: &'a dyn ProjectRegistry,
    project_id: &'a str,
    local_root: Option<&'a Path>,
    export: ExportPaths<'a>,
    roots: Option<EnumerateReply>,
}

impl<'a> CopyPaths<'a> {
    pub(super) fn new(
        registry: &'a dyn ProjectRegistry,
        project_id: &'a str,
        local_root: Option<&'a Path>,
    ) -> Self {
        Self {
            registry,
            project_id,
            local_root,
            export: ExportPaths::for_project(registry, project_id),
            roots: None,
        }
    }

    pub(crate) fn capture(&mut self, path: &Path) -> Result<Result<CopyPath, PathDrop>, String> {
        if let Some((root, relative)) = self.local_root.and_then(|root| {
            path.strip_prefix(root)
                .ok()
                .map(|relative| (root, relative))
        }) {
            // A nested project or checkout can own a path below the selected root.
            let reply = self.export.resolve(path)?;
            if reply.gone || reply.project_id != self.project_id {
                return Ok(Err(PathDrop::MachineLocalPath));
            }
            let Presence::Present(records) = &reply.root_records else {
                return Ok(Err(PathDrop::MachineLocalPath));
            };
            let matching = records
                .iter()
                .filter(|record| usable_for_copy(record))
                .map(|record| Path::new(&record.root))
                .filter(|candidate| path.starts_with(candidate))
                .max_by_key(|candidate| candidate.components().count());
            if matching != Some(root) {
                return Ok(self.export.export(path)?.map(CopyPath::Portable));
            }
            let Some(relative) = relative.to_str() else {
                return Ok(Err(PathDrop::UnsafePath));
            };
            let local = LocalPath {
                project_id: self.project_id.to_owned(),
                local_root: root.to_path_buf(),
                relative_path: relative.replace(std::path::MAIN_SEPARATOR, "/"),
            };
            return Ok(local.path().map(|_| CopyPath::Local(local)));
        }
        Ok(self.export.export(path)?.map(CopyPath::Portable))
    }

    pub(super) fn project(&mut self, path: &CopyPath) -> Result<Result<PathBuf, PathDrop>, String> {
        Ok(match path {
            CopyPath::Portable(path) => {
                if self.roots.is_none() {
                    self.roots = Some(self.registry.enumerate()?);
                }
                import_path(path, self.roots.as_ref().expect("roots were loaded"))
            }
            CopyPath::Local(path) => path.path(),
        })
    }
}
