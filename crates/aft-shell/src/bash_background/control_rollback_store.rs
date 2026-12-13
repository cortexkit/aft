use super::*;
use crate::bash_background::persistence::{resolve_task_layout, TaskLayout, TaskPaths};
use std::{ffi::OsString, sync::Arc};

pub(super) const ARCHIVE: &str = "control-rollback.bytes";
pub(super) const MANIFEST: &str = "control-rollback.json";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(in crate::bash_background) struct DurableCapture {
    // Keep roots separately in task metadata so loss of both capture files
    // still produces a warning for every affected root.
    roots: Vec<OsString>,
    #[serde(default)]
    checkout: Option<OsString>,
    manifest_hash: Option<[u8; 32]>,
}

#[derive(Serialize, Deserialize)]
struct Manifest {
    archive_len: u64,
    roots: Vec<Option<SavedRoot>>,
}

#[derive(Serialize, Deserialize)]
struct SavedRoot {
    identity: (u64, u64),
    entries: Vec<(OsString, Entry)>,
    unverified: BTreeSet<OsString>,
    targets: BTreeSet<OsString>,
    hops: BTreeSet<OsString>,
    routed: BTreeSet<OsString>,
    capped: bool,
    #[serde(default)]
    git: Option<GitBaseline>,
}

pub(super) fn new_archive(dir: &PinnedDir) -> io::Result<File> {
    dir.open_new_file(OsStr::new(ARCHIVE))
}

impl DurableCapture {
    pub(super) fn save(capture: &Capture, dir: &PinnedDir) -> Self {
        Self {
            roots: capture
                .roots
                .iter()
                .map(|root| root.path.as_os_str().to_owned())
                .collect(),
            checkout: capture
                .checkout
                .as_deref()
                .map(|path| path.as_os_str().to_owned()),
            manifest_hash: Self::write_manifest(capture, dir).ok(),
        }
    }

    fn write_manifest(capture: &Capture, dir: &PinnedDir) -> io::Result<[u8; 32]> {
        let archive = capture.archive.as_ref().ok_or(io::ErrorKind::NotFound)?;
        archive.sync_all()?;
        let manifest = Manifest {
            archive_len: archive.metadata()?.len(),
            roots: capture
                .roots
                .iter()
                .map(|root| {
                    root.before
                        .as_ref()
                        .ok()
                        .and_then(|(dir, scan)| SavedRoot::new(dir, scan).ok())
                })
                .collect(),
        };
        let bytes = serde_json::to_vec(&manifest)?;
        if bytes.len() as u64 > storage_limit(capture.roots.len()) {
            return Err(io::ErrorKind::InvalidData.into());
        }
        let mut file = dir.open_new_file(OsStr::new(MANIFEST))?;
        file.write_all(&bytes)?;
        file.sync_all()?;
        File::open(fd_path(dir, OsStr::new(".")))?.sync_all()?;
        Ok(*blake3::hash(&bytes).as_bytes())
    }

    pub(in crate::bash_background) fn restore(&self, paths: &TaskPaths, project: &Path) -> Capture {
        // The unrestricted Standard fallback does not hide the store from the
        // worker. A worker there could alter both the capture and its metadata;
        // these integrity checks make recovery best effort, not a boundary.
        let (archive, mut scans) = match self.read_manifest(paths) {
            Ok((archive, manifest)) => (Some(archive), manifest.roots.into_iter()),
            Err(_) => (None, Vec::new().into_iter()),
        };
        let roots = self
            .roots
            .iter()
            .map(|path| {
                let path = PathBuf::from(path);
                let before = scans
                    .next()
                    .flatten()
                    .ok_or_else(|| io::Error::from(io::ErrorKind::InvalidData))
                    .and_then(|scan| {
                        let dir = open_root(&path)?;
                        if identity(&dir)? != scan.identity {
                            return Err(io::ErrorKind::InvalidData.into());
                        }
                        Ok((dir, scan.into_scan()))
                    });
                Root { path, before }
            })
            .collect();
        Capture {
            roots,
            archive,
            project: project.to_owned(),
            checkout: self.checkout.as_ref().map(PathBuf::from),
        }
    }

    fn read_manifest(&self, paths: &TaskPaths) -> io::Result<(File, Manifest)> {
        let hash = self.manifest_hash.ok_or(io::ErrorKind::InvalidData)?;
        let dir = open_store(paths)?;
        let mut file = open_private(&dir, MANIFEST)?;
        let len = file.metadata()?.len();
        let limit = storage_limit(self.roots.len());
        if len > limit {
            return Err(io::ErrorKind::InvalidData.into());
        }
        let mut bytes = vec![0; usize::try_from(len).map_err(io::Error::other)?];
        file.read_exact(&mut bytes)?;
        if blake3::hash(&bytes).as_bytes() != &hash {
            return Err(io::ErrorKind::InvalidData.into());
        }
        let manifest: Manifest = serde_json::from_slice(&bytes)?;
        let archive = open_private(&dir, ARCHIVE)?;
        if manifest.roots.len() != self.roots.len()
            || manifest.archive_len > limit
            || archive.metadata()?.len() != manifest.archive_len
        {
            return Err(io::ErrorKind::InvalidData.into());
        }
        Ok((archive, manifest))
    }

    pub(in crate::bash_background) fn remove_files(paths: &TaskPaths) {
        if let Ok(dir) = open_store(paths) {
            for name in [ARCHIVE, MANIFEST] {
                let _ = dir.remove_file(OsStr::new(name));
            }
        }
    }
}

impl SavedRoot {
    fn new(dir: &PinnedDir, scan: &Scan) -> io::Result<Self> {
        Ok(Self {
            identity: identity(dir)?,
            entries: scan
                .entries
                .iter()
                .map(|(path, entry)| (path.as_os_str().to_owned(), entry.clone()))
                .collect(),
            unverified: encode_paths(&scan.unverified),
            targets: encode_paths(&scan.targets),
            hops: encode_paths(&scan.hops),
            routed: encode_paths(&scan.routed),
            capped: scan.capped,
            git: scan.git.clone(),
        })
    }

    fn into_scan(self) -> Scan {
        Scan {
            entries: self
                .entries
                .into_iter()
                .map(|(path, entry)| (PathBuf::from(path), entry))
                .collect(),
            unverified: self.unverified.into_iter().map(PathBuf::from).collect(),
            targets: self.targets.into_iter().map(PathBuf::from).collect(),
            hops: self.hops.into_iter().map(PathBuf::from).collect(),
            routed: self.routed.into_iter().map(PathBuf::from).collect(),
            capped: self.capped,
            git: self.git,
        }
    }
}

fn encode_paths(paths: &BTreeSet<PathBuf>) -> BTreeSet<OsString> {
    paths
        .iter()
        .map(|path| path.as_os_str().to_owned())
        .collect()
}

fn identity(dir: &PinnedDir) -> io::Result<(u64, u64)> {
    let metadata = fs::metadata(fd_path(dir, OsStr::new(".")))?;
    Ok((metadata.dev(), metadata.ino()))
}

fn open_store(paths: &TaskPaths) -> io::Result<Arc<PinnedDir>> {
    if paths.layout != TaskLayout::Directory {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let task = resolve_task_layout(&paths.session_dir, &paths.task_id)?;
    if task.paths.layout != TaskLayout::Directory {
        return Err(io::ErrorKind::InvalidData.into());
    }
    Ok(task.dirs.control)
}

fn open_private(dir: &PinnedDir, name: &str) -> io::Result<File> {
    let file = dir.open_file(OsStr::new(name), false)?;
    let metadata = file.metadata()?;
    if metadata.mode() & 0o077 != 0
        || metadata.uid() != unsafe { libc::geteuid() }
        || metadata.nlink() != 1
    {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    Ok(file)
}

fn storage_limit(roots: usize) -> u64 {
    // Both the copied bytes and the bounded path census are limited per root.
    HASH_BUDGET.saturating_mul(roots.max(1) as u64)
}
