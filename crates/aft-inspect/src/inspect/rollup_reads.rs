//! Live inputs to an otherwise contribution-backed rollup. Resolver candidate
//! lookups only depend on presence and type, not on the contents of source files.

use std::cell::RefCell;
use std::collections::HashMap;
use std::io::{self, ErrorKind};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use aft_base::file_identity::{self, FileIdentity};
use aft_base::network_share::look;
use oxc_resolver::{FileMetadata, FileSystem, FileSystemOs, ResolveError};

thread_local! {
    static READS: RefCell<Option<ReadSet>> = const { RefCell::new(None) };
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum Probe {
    Contents,
    Marker,
    IsFile,
    Metadata,
    SymlinkMetadata,
    Canonicalize,
    ReadLink,
}

#[derive(PartialEq, Eq)]
enum Observation {
    Missing(ErrorKind),
    File(FileIdentity, u64, SystemTime, bool),
    IsFile(bool),
    Type(bool, bool, bool),
    Path(PathBuf),
    Unverifiable,
}

#[derive(Default)]
pub(super) struct ReadSet {
    probes: HashMap<Probe, HashMap<PathBuf, Observation>>,
    unstable: bool,
}

impl ReadSet {
    pub(super) fn capture<T>(rollup: impl FnOnce() -> T) -> (T, Self) {
        struct Clear;
        impl Drop for Clear {
            fn drop(&mut self) {
                READS.with(|slot| slot.take());
            }
        }
        let _clear = Clear;
        READS.with(|slot| slot.replace(Some(Self::default())));
        (rollup(), READS.with(|slot| slot.take().unwrap()))
    }

    pub(super) fn is_current(&self) -> bool {
        !self.unstable
            && self.probes.iter().all(|(probe, files)| {
                files
                    .iter()
                    .all(|(path, prior)| *prior == probe.observe(path))
            })
    }

    pub(super) fn estimated_bytes(&self) -> u64 {
        self.probes
            .values()
            .flat_map(|files| files.iter())
            .map(|(path, observed)| {
                crate::memory::path_bytes(path)
                    + std::mem::size_of::<Observation>() as u64
                    + match observed {
                        Observation::Path(target) => crate::memory::path_bytes(target),
                        _ => 0,
                    }
            })
            .sum()
    }

    #[cfg(test)]
    pub(super) fn marker_count(&self) -> usize {
        self.probes.get(&Probe::Marker).map_or(0, HashMap::len)
    }
}

impl Probe {
    fn observe(self, path: &Path) -> Observation {
        match self {
            Self::Contents | Self::Marker => match guarded(path, file_identity::metadata) {
                Ok((metadata, identity)) if identity != FileIdentity::Unavailable => metadata
                    .modified()
                    .map(|mtime| {
                        Observation::File(identity, metadata.len(), mtime, metadata.is_file())
                    })
                    .unwrap_or(Observation::Unverifiable),
                Err(error) if error.kind() == ErrorKind::NotFound => {
                    Observation::Missing(error.kind())
                }
                _ => Observation::Unverifiable,
            },
            Self::IsFile => Observation::IsFile(look::is_file(path)),
            Self::Metadata => metadata_observation(&guarded(path, FileSystemOs::metadata)),
            Self::SymlinkMetadata => {
                metadata_observation(&guarded(path, FileSystemOs::symlink_metadata))
            }
            Self::Canonicalize => path_observation(&look::canonicalize(path)),
            Self::ReadLink => link_observation(&guarded_link(path, FileSystemOs::read_link)),
        }
    }

    fn record(self, path: &Path, observed: impl FnOnce() -> Observation) {
        READS.with(|slot| {
            let mut slot = slot.borrow_mut();
            if let Some(reads) = slot.as_mut() {
                let observed = observed();
                reads.unstable |= observed == Observation::Unverifiable;
                let files = reads.probes.entry(self).or_default();
                if let Some(prior) = files.get(path) {
                    reads.unstable |= *prior != observed;
                } else {
                    files.insert(path.to_owned(), observed);
                }
            }
        });
    }
}

fn metadata_observation(result: &io::Result<FileMetadata>) -> Observation {
    match result {
        Ok(metadata) => {
            Observation::Type(metadata.is_file(), metadata.is_dir(), metadata.is_symlink())
        }
        Err(error) => Observation::Missing(error.kind()),
    }
}

fn path_observation(result: &io::Result<PathBuf>) -> Observation {
    match result {
        Ok(path) => Observation::Path(path.clone()),
        Err(error) => Observation::Missing(error.kind()),
    }
}

fn link_observation(result: &Result<PathBuf, ResolveError>) -> Observation {
    match result {
        Ok(path) => Observation::Path(path.clone()),
        Err(_) => Observation::Unverifiable,
    }
}

/// Run `lookup` on `path`, which an import, a setting or a link of the project
/// can have named. The resolver joins such paths itself, so the check for
/// network shares has to be in front of every lookup it makes.
fn guarded<T>(path: &Path, lookup: impl FnOnce(&Path) -> io::Result<T>) -> io::Result<T> {
    look::check(path)?;
    lookup(path)
}

fn guarded_link(
    path: &Path,
    lookup: impl FnOnce(&Path) -> Result<PathBuf, ResolveError>,
) -> Result<PathBuf, ResolveError> {
    look::check(path)?;
    lookup(path)
}

pub(super) fn is_file(path: &Path) -> bool {
    let result = look::is_file(path);
    Probe::IsFile.record(path, || Observation::IsFile(result));
    result
}

pub(super) fn canonicalize(path: &Path) -> io::Result<PathBuf> {
    let result = look::canonicalize(path);
    Probe::Canonicalize.record(path, || path_observation(&result));
    result
}

pub(super) fn read_config(path: &Path) -> io::Result<String> {
    read_contents(path, || {
        guarded(path, |path| crate::bounded_io::read_content_to_string(path))
    })
}

pub(super) fn read_contents<T>(path: &Path, read: impl FnOnce() -> T) -> T {
    Probe::Contents.record(path, || Probe::Contents.observe(path));
    read()
}

pub(super) fn generated(project_root: &Path, relative_file: &str, hint: Option<bool>) -> bool {
    let path = Path::new(relative_file);
    if hint.is_none()
        && READS.with(|slot| slot.borrow().is_some())
        && !super::generated::relative_shape_is_generated(project_root, path)
    {
        let absolute = project_root.join(path);
        Probe::Marker.record(&absolute, || Probe::Marker.observe(&absolute));
    }
    super::generated::is_generated_file_with_cached_hint(project_root, relative_file, hint)
}

pub(super) struct ResolverFs(FileSystemOs);

impl FileSystem for ResolverFs {
    fn new() -> Self {
        Self(FileSystemOs::new())
    }

    fn read(&self, path: &Path) -> io::Result<Vec<u8>> {
        read_contents(path, || {
            guarded(path, |path| {
                aft_base::cloud_files::require_local(path)?;
                self.0.read(path)
            })
        })
    }

    fn read_to_string(&self, path: &Path) -> io::Result<String> {
        read_contents(path, || {
            guarded(path, |path| {
                aft_base::cloud_files::require_local(path)?;
                self.0.read_to_string(path)
            })
        })
    }

    fn metadata(&self, path: &Path) -> io::Result<FileMetadata> {
        let result = guarded(path, |path| self.0.metadata(path));
        Probe::Metadata.record(path, || metadata_observation(&result));
        result
    }

    fn symlink_metadata(&self, path: &Path) -> io::Result<FileMetadata> {
        let result = guarded(path, |path| self.0.symlink_metadata(path));
        Probe::SymlinkMetadata.record(path, || metadata_observation(&result));
        result
    }

    fn read_link(&self, path: &Path) -> Result<PathBuf, ResolveError> {
        let result = guarded_link(path, |path| self.0.read_link(path));
        Probe::ReadLink.record(path, || link_observation(&result));
        result
    }

    fn canonicalize(&self, path: &Path) -> io::Result<PathBuf> {
        canonicalize(path)
    }
}
