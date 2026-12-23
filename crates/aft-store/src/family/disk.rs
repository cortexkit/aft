//! Bounded, read-only accounting of the physical files in a family.

use std::collections::HashSet;
use std::fs::{self, DirEntry, Metadata, ReadDir};
use std::io::{self, ErrorKind};
use std::path::{Path, PathBuf};
use std::time::{Instant, SystemTime};

use super::{Layout, MANIFEST_PREFIX, Manifest, canonical_number, record};
use crate::ids::{FamilyId, Generation, SegmentId};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DiskUsageStop {
    EntryCap,
    Deadline,
    UnreadableDirectory,
    UnreadableEntry,
    UnreadableManifest,
}

/// A best-effort byte count. If `stop` is set, the scan did not finish.
#[derive(Clone, Copy, Debug)]
pub struct DiskUsage {
    pub bytes: u64,
    pub examined: usize,
    pub stop: Option<DiskUsageStop>,
    /// When the first slice contributing to this count started.
    pub started_at: Instant,
    reuse: Option<ReuseKey>,
}

/// A pending disk walk. Use one per sampler and only for the same family.
#[derive(Debug, Default)]
pub struct DiskUsageContinuation(Option<WalkProgress>);

impl DiskUsageContinuation {
    /// When the pending walk started, if there is work to resume.
    pub fn started_at(&self) -> Option<Instant> {
        self.0.as_ref().map(|progress| progress.started_at)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct ReuseKey {
    generation: Generation,
    root_entries: usize,
    stamps: DirectoryStamps,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct DirectoryStamps {
    family: SystemTime,
    builds: Option<SystemTime>,
    kept: Option<SystemTime>,
    tmp: Option<SystemTime>,
    segments: Option<SystemTime>,
}

impl DirectoryStamps {
    fn read(layout: &Layout) -> Option<Self> {
        fn modified(path: &Path) -> Option<Option<SystemTime>> {
            match fs::symlink_metadata(path) {
                Ok(meta) => meta.modified().ok().map(Some),
                Err(error) if error.kind() == ErrorKind::NotFound => Some(None),
                Err(_) => None,
            }
        }
        // Directory timestamps are hints for changes outside the manifest,
        // not evidence that no new generation has been published.
        Some(Self {
            family: fs::metadata(&layout.dir).ok()?.modified().ok()?,
            builds: modified(&layout.dir.join("builds"))?,
            kept: modified(&layout.dir.join("kept"))?,
            tmp: modified(&layout.tmp_dir())?,
            segments: modified(&layout.segments_dir())?,
        })
    }
}

/// Measures a family without opening a snapshot or taking a lease. Published
/// lengths come from the newest readable manifest and don't use the walk's
/// entry allowance. Discovery and the walk both stop at the deadline. Returns
/// `None` to reuse `previous` when bounded discovery finds the same published
/// generation and the root entry count and directory stamps still match. Pass
/// a previous sample only for the same family.
#[must_use]
pub fn measure_disk_usage(
    dir: &Path,
    family: FamilyId,
    previous: Option<DiskUsage>,
    entry_cap: usize,
    deadline: Instant,
) -> Option<DiskUsage> {
    measure_disk_usage_slice(
        dir,
        family,
        previous,
        entry_cap,
        Instant::now(),
        deadline,
        &mut DiskUsageContinuation::default(),
    )
}

/// Measure at most one slice of a walk, retaining its cursor if the walk
/// runs out of time or entries. A new publication or a change to the
/// directories' modification times invalidates the cursor. `started_at`
/// is the current slice's start; a resumed count keeps its original start.
#[must_use]
pub fn measure_disk_usage_slice(
    dir: &Path,
    family: FamilyId,
    previous: Option<DiskUsage>,
    entry_cap: usize,
    started_at: Instant,
    deadline: Instant,
    continuation: &mut DiskUsageContinuation,
) -> Option<DiskUsage> {
    let layout = Layout::new(dir);
    let stamps = DirectoryStamps::read(&layout);
    measure_with_stamps(
        &layout,
        family,
        previous,
        Scan::new(entry_cap, started_at, deadline),
        stamps,
        continuation,
    )
}

fn measure_with_stamps(
    layout: &Layout,
    family: FamilyId,
    previous: Option<DiskUsage>,
    mut scan: Scan,
    stamps: Option<DirectoryStamps>,
    continuation: &mut DiskUsageContinuation,
) -> Option<DiskUsage> {
    let root = match scan.read_root(layout) {
        Ok(root) => root,
        Err(stop) => return Some(scan.finish(Some(stop), None)),
    };
    // A newer manifest name that could not be validated may still be in the
    // middle of being written. Only reuse work for the highest name seen.
    let highest = root
        .manifests
        .iter()
        .map(|(number, _)| *number)
        .max()
        .map_or(Generation::EMPTY, Generation::new);
    let key = stamps.map(|stamps| ReuseKey {
        generation: highest,
        root_entries: root.entries.len(),
        stamps,
    });
    let progress = continuation
        .0
        .take()
        .filter(|progress| Some(progress.key) == key);
    let (mut walk, key) = if let Some(progress) = progress {
        // Discovery still costs entries on this slice, but its entries were
        // already included in the running total on the first slice.
        scan.entry_cap = (scan.entry_cap - scan.examined).saturating_add(progress.examined);
        scan.examined = progress.examined;
        scan.bytes = progress.bytes;
        scan.started_at = progress.started_at;
        (progress.walk, Some(progress.key))
    } else {
        if key.is_some() && previous.is_some_and(|old| old.reuse == key) {
            return None;
        }
        let (manifest, manifest_bytes) = match scan.manifest(family, root.manifests) {
            Ok(result) => result,
            Err(stop) => return Some(scan.finish(Some(stop), None)),
        };
        let key = key.filter(|key| key.generation == manifest.generation());
        (
            Walk::new(layout, root.entries, manifest, manifest_bytes, &mut scan),
            key,
        )
    };
    let stop = walk.advance(&mut scan).err();
    if let Some(key) = key
        && matches!(
            stop,
            Some(DiskUsageStop::EntryCap | DiskUsageStop::Deadline)
        )
    {
        continuation.0 = Some(WalkProgress {
            walk,
            key,
            bytes: scan.bytes,
            examined: scan.examined,
            started_at: scan.started_at,
        });
    }
    Some(scan.finish(stop, key))
}

struct Scan {
    bytes: u64,
    examined: usize,
    entry_cap: usize,
    started_at: Instant,
    deadline: Instant,
}

struct RootEntries {
    entries: Vec<DirEntry>,
    manifests: Vec<(u64, PathBuf)>,
}

#[derive(Debug)]
struct WalkProgress {
    walk: Walk,
    key: ReuseKey,
    bytes: u64,
    examined: usize,
    started_at: Instant,
}

#[derive(Debug)]
struct Walk {
    root: std::vec::IntoIter<DirEntry>,
    pending: Vec<PathBuf>,
    current: Option<(ReadDir, bool)>,
    current_manifest: Option<PathBuf>,
    segments: PathBuf,
    kept: PathBuf,
    manifest: Manifest,
    covered_states: HashSet<PathBuf>,
    seen_segments: HashSet<FileId>,
}

impl Walk {
    fn new(
        layout: &Layout,
        entries: Vec<DirEntry>,
        manifest: Manifest,
        manifest_bytes: u64,
        scan: &mut Scan,
    ) -> Self {
        scan.add(manifest_bytes);
        for segment in manifest.segments() {
            scan.add(segment.len);
        }
        let mut covered_states = HashSet::new();
        for state in manifest.checkouts() {
            covered_states.insert(layout.state(state.checkout, state.number));
            scan.add(record::encoded_len(state.len));
        }
        Self {
            root: entries.into_iter(),
            pending: Vec::new(),
            current: None,
            current_manifest: (manifest_bytes != 0).then(|| layout.manifest(manifest.generation())),
            segments: layout.segments_dir(),
            kept: layout.dir.join("kept"),
            manifest,
            covered_states,
            seen_segments: HashSet::new(),
        }
    }

    fn advance(&mut self, scan: &mut Scan) -> Result<(), DiskUsageStop> {
        while !self.root.as_slice().is_empty() {
            scan.check_deadline()?;
            let entry = self.root.next().unwrap();
            if self
                .current_manifest
                .as_ref()
                .is_none_or(|path| entry.path() != *path)
            {
                self.measure_entry(entry, scan)?;
            }
        }
        loop {
            let Some((entries, is_segments_dir)) = self.current.as_mut() else {
                let Some(dir) = self.pending.last() else {
                    return Ok(());
                };
                let entries = scan.open_dir(dir)?;
                self.current = Some((entries, *dir == self.segments));
                self.pending.pop();
                continue;
            };
            // Strays share a directory with published segments. Enumerate the
            // names, but never stat files already sized by the manifest.
            let covered = |entry: &DirEntry| {
                if *is_segments_dir {
                    published_segment(entry, &self.manifest)
                } else {
                    !self.covered_states.is_empty() && self.covered_states.contains(&entry.path())
                }
            };
            match scan.next_entry(entries, covered)? {
                Some(entry) => self.measure_entry(entry, scan)?,
                None => self.current = None,
            }
        }
    }

    fn measure_entry(&mut self, entry: DirEntry, scan: &mut Scan) -> Result<(), DiskUsageStop> {
        let kind = file_type(&entry)?;
        let path = entry.path();
        if kind.is_dir() {
            self.pending.push(path);
        } else if kind.is_file() {
            let metadata = entry
                .metadata()
                .map_err(|_| DiskUsageStop::UnreadableEntry)?;
            let kept_graph = path.starts_with(&self.kept) && entry.file_name() == "graph.seg";
            let stray_segment =
                path.parent() == Some(self.segments.as_path()) && segment_id(&entry).is_some();
            if (kept_graph || stray_segment)
                && !self
                    .charge_segment(&path, &metadata, kept_graph)
                    .map_err(|_| DiskUsageStop::UnreadableEntry)?
            {
                return Ok(());
            }
            scan.add(metadata.len());
        }
        Ok(())
    }

    fn charge_segment(&mut self, path: &Path, metadata: &Metadata, kept: bool) -> io::Result<bool> {
        let Some((identity, linked)) = file_identity(path, metadata)? else {
            return Ok(true);
        };
        if kept && linked {
            let file = crate::fs::open_read(path)?;
            let id = crate::segment::linked_id(&file)?;
            if self.manifest.segment(id).is_some() {
                // Current segments are already charged by the manifest. Only
                // skip the alias if it really is the same file at both names.
                let canonical = self.segments.join(format!("{id}.seg"));
                match fs::symlink_metadata(&canonical) {
                    Ok(meta) if meta.is_file() => {
                        if file_identity(&canonical, &meta)?.is_some_and(|(id, _)| id == identity) {
                            return Ok(false);
                        }
                    }
                    Ok(_) => {}
                    Err(error) if error.kind() == ErrorKind::NotFound => {}
                    Err(error) => return Err(error),
                }
            }
        }
        Ok(self.seen_segments.insert(identity))
    }
}

#[derive(Debug, Hash, PartialEq, Eq)]
struct FileId(u64, u128);

/// Whether `file` is still the file `path` names. A filesystem that cannot
/// tell files apart counts as one where it is.
pub(super) fn names_open_file(path: &Path, file: &fs::File) -> io::Result<bool> {
    #[cfg(unix)]
    let identity = |file: &fs::File| file_identity(path, &file.metadata()?);
    #[cfg(windows)]
    let identity = handle_identity;
    let named = match crate::fs::open_read(path) {
        Ok(named) => named,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error),
    };
    Ok(identity(&named)?.map(|(id, _)| id) == identity(file)?.map(|(id, _)| id))
}

#[cfg(unix)]
fn file_identity(_path: &Path, metadata: &Metadata) -> io::Result<Option<(FileId, bool)>> {
    use std::os::unix::fs::MetadataExt;

    Ok(Some((
        FileId(metadata.dev(), metadata.ino().into()),
        metadata.nlink() > 1,
    )))
}

#[cfg(windows)]
fn file_identity(path: &Path, _metadata: &Metadata) -> io::Result<Option<(FileId, bool)>> {
    handle_identity(&crate::fs::open_read(path)?)
}

#[cfg(windows)]
fn handle_identity(file: &fs::File) -> io::Result<Option<(FileId, bool)>> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{
        BY_HANDLE_FILE_INFORMATION, FILE_ID_INFO, FileIdInfo, GetFileInformationByHandle,
        GetFileInformationByHandleEx,
    };

    let handle = file.as_raw_handle();
    let mut basic = BY_HANDLE_FILE_INFORMATION::default();
    // SAFETY: the live file handle and output pointer are valid for the call.
    if unsafe { GetFileInformationByHandle(handle, &raw mut basic) } == 0 {
        return Err(io::Error::last_os_error());
    }
    let mut id = FILE_ID_INFO::default();
    // SAFETY: the live handle and the sized FILE_ID_INFO buffer are valid.
    if unsafe {
        GetFileInformationByHandleEx(
            handle,
            FileIdInfo,
            (&raw mut id).cast(),
            size_of::<FILE_ID_INFO>() as u32,
        )
    } == 0
    {
        if basic.nNumberOfLinks <= 1 {
            // Some filesystems cannot supply an extended file ID and do
            // not support hard links. Count their sole name normally.
            return Ok(None);
        }
        return Err(io::Error::last_os_error());
    }
    Ok(Some((
        FileId(
            id.VolumeSerialNumber,
            u128::from_le_bytes(id.FileId.Identifier),
        ),
        basic.nNumberOfLinks > 1,
    )))
}

impl Scan {
    fn new(entry_cap: usize, started_at: Instant, deadline: Instant) -> Self {
        Self {
            bytes: 0,
            examined: 0,
            entry_cap,
            started_at,
            deadline,
        }
    }

    fn finish(self, stop: Option<DiskUsageStop>, reuse: Option<ReuseKey>) -> DiskUsage {
        // A fresh time budget or a retry after an I/O failure may finish even
        // when the directory stamps don't change.
        let reuse = match stop {
            None | Some(DiskUsageStop::EntryCap) => reuse,
            _ => None,
        };
        DiskUsage {
            bytes: self.bytes,
            examined: self.examined,
            stop,
            started_at: self.started_at,
            reuse,
        }
    }

    fn read_root(&mut self, layout: &Layout) -> Result<RootEntries, DiskUsageStop> {
        let mut entries = self.open_dir(&layout.dir)?;
        let mut root = Vec::new();
        let mut manifests = Vec::new();
        while let Some(entry) = self.next_entry(&mut entries, |_| false)? {
            if let Some(number) = entry
                .file_name()
                .to_str()
                .and_then(|name| name.strip_prefix(MANIFEST_PREFIX))
                .and_then(canonical_number)
                && file_type(&entry)?.is_file()
            {
                manifests.push((number, entry.path()));
            }
            root.push(entry);
        }
        Ok(RootEntries {
            entries: root,
            manifests,
        })
    }

    fn manifest(
        &self,
        family: FamilyId,
        mut manifests: Vec<(u64, PathBuf)>,
    ) -> Result<(Manifest, u64), DiskUsageStop> {
        manifests.sort_unstable_by_key(|(number, _)| std::cmp::Reverse(*number));
        for (number, path) in manifests {
            self.check_deadline()?;
            match read_manifest(&path, family, number) {
                Ok(decoded) => return Ok(decoded),
                Err(record::RecordError::Invalid(_)) => {}
                Err(record::RecordError::Io(error)) if error.kind() == ErrorKind::NotFound => {}
                Err(_) => return Err(DiskUsageStop::UnreadableManifest),
            }
        }
        Ok((Manifest::empty(), 0))
    }

    fn check_deadline(&self) -> Result<(), DiskUsageStop> {
        if Instant::now() >= self.deadline {
            return Err(DiskUsageStop::Deadline);
        }
        Ok(())
    }

    fn check_budget(&self) -> Result<(), DiskUsageStop> {
        if self.examined >= self.entry_cap {
            return Err(DiskUsageStop::EntryCap);
        }
        self.check_deadline()
    }

    fn open_dir(&self, path: &Path) -> Result<ReadDir, DiskUsageStop> {
        self.check_budget()?;
        fs::read_dir(path).map_err(|_| DiskUsageStop::UnreadableDirectory)
    }

    fn next_entry(
        &mut self,
        entries: &mut ReadDir,
        covered: impl Fn(&DirEntry) -> bool,
    ) -> Result<Option<DirEntry>, DiskUsageStop> {
        loop {
            // Don't advance even to check for EOF once either limit is hit.
            // Without observing EOF, the count must be marked partial.
            self.check_budget()?;
            match entries.next() {
                Some(Ok(entry)) if covered(&entry) => continue,
                Some(entry) => {
                    self.examined += 1;
                    return entry.map(Some).map_err(|_| DiskUsageStop::UnreadableEntry);
                }
                None => return Ok(None),
            }
        }
    }

    fn add(&mut self, len: u64) {
        self.bytes = self.bytes.saturating_add(len);
    }
}

fn file_type(entry: &DirEntry) -> Result<fs::FileType, DiskUsageStop> {
    entry
        .file_type()
        .map_err(|_| DiskUsageStop::UnreadableEntry)
}

pub(super) fn read_manifest(
    path: &Path,
    family: FamilyId,
    number: u64,
) -> Result<(Manifest, u64), record::RecordError> {
    let payload = record::read(path, record::Kind::Manifest, family, number)?;
    let manifest = Manifest::decode(Generation::new(number), &payload)?;
    Ok((manifest, record::encoded_len(payload.len() as u64)))
}

fn published_segment(entry: &DirEntry, manifest: &Manifest) -> bool {
    segment_id(entry).is_some_and(|id| manifest.segment(id).is_some())
}

fn segment_id(entry: &DirEntry) -> Option<SegmentId> {
    entry
        .file_name()
        .to_str()
        .and_then(|name| name.strip_suffix(".seg"))
        .and_then(canonical_number)
        .map(SegmentId::new)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::family::{Family, Publication};
    use crate::ids::Digest128;
    use std::time::Duration;

    #[test]
    fn disk_usage_detects_a_new_generation_even_with_identical_directory_stamps() {
        let dir = tempfile::tempdir().unwrap();
        let id = FamilyId::from_digest(Digest128::of(b"disk usage test"));
        let family = Family::open(dir.path(), id).unwrap();
        let mut writer = family.try_write().unwrap().unwrap();
        let first = writer.publish(&Publication::default()).unwrap().generation;
        let layout = Layout::new(dir.path());
        let stamps = DirectoryStamps::read(&layout).unwrap();
        let start = Instant::now();
        let deadline = start + Duration::from_secs(60);
        let sample = |previous, cap| {
            measure_with_stamps(
                &layout,
                id,
                previous,
                Scan::new(cap, start, deadline),
                Some(stamps),
                &mut Default::default(),
            )
        };
        let previous = sample(None, 256).unwrap();
        assert_eq!(previous.stop, None);
        assert!(sample(Some(previous), 256).is_none());
        let capped = sample(Some(previous), 1).unwrap();
        assert_eq!(capped.stop, Some(DiskUsageStop::EntryCap));
        assert_eq!(capped.examined, 1);

        let second = writer.publish(&Publication::default()).unwrap().generation;
        // Replace one manifest with another so the root count also matches.
        fs::remove_file(layout.manifest(first)).unwrap();
        let next = sample(Some(previous), 256).unwrap();
        assert_eq!(next.stop, None);
        assert_eq!(next.reuse.unwrap().generation, second);
        assert_eq!(
            next.reuse.unwrap().root_entries,
            previous.reuse.unwrap().root_entries
        );
    }

    #[test]
    fn disk_usage_does_not_reuse_a_sample_taken_during_manifest_write() {
        let dir = tempfile::tempdir().unwrap();
        let id = FamilyId::from_digest(Digest128::of(b"disk usage test"));
        let layout = Layout::new(dir.path());
        let generation = Generation::new(1);
        let path = layout.manifest(generation);
        fs::write(&path, b"incomplete").unwrap();
        let stamps = DirectoryStamps::read(&layout).unwrap();
        let start = Instant::now();
        let deadline = start + Duration::from_secs(60);
        let sample = |previous| {
            measure_with_stamps(
                &layout,
                id,
                previous,
                Scan::new(256, start, deadline),
                Some(stamps),
                &mut Default::default(),
            )
            .unwrap()
        };
        let previous = sample(None);
        assert_eq!(previous.bytes, 10);

        let manifest = Manifest::new(generation, 0, SegmentId::new(1), vec![], vec![]);
        let record = record::encode(
            record::Kind::Manifest,
            id,
            generation.get(),
            &manifest.encode(),
        );
        fs::write(path, &record).unwrap();
        let next = sample(Some(previous));
        assert_eq!(next.stop, None);
        assert_eq!(next.bytes, record.len() as u64);
    }

    #[test]
    fn disk_usage_retries_after_a_deadline_stop_with_unchanged_stamps() {
        let dir = tempfile::tempdir().unwrap();
        let id = FamilyId::from_digest(Digest128::of(b"disk usage test"));
        let layout = Layout::new(dir.path());
        fs::write(layout.dir.join("scratch"), b"scratch bytes").unwrap();
        let start = Instant::now();
        let mut scan = Scan::new(16, start, start + Duration::from_secs(60));
        let root = scan.read_root(&layout).unwrap();
        let reuse = ReuseKey {
            generation: Generation::EMPTY,
            root_entries: root.entries.len(),
            stamps: DirectoryStamps::read(&layout).unwrap(),
        };
        let (manifest, manifest_bytes) = scan.manifest(id, root.manifests).unwrap();

        // Expire only after discovery, when there is a matching key to reuse.
        scan.deadline = Instant::now();
        let stop = Walk::new(&layout, root.entries, manifest, manifest_bytes, &mut scan)
            .advance(&mut scan)
            .err();
        assert_eq!(stop, Some(DiskUsageStop::Deadline));
        let previous = scan.finish(stop, Some(reuse));

        let deadline = Instant::now() + Duration::from_secs(60);
        let next = measure_disk_usage(dir.path(), id, Some(previous), 16, deadline)
            .expect("an unchanged directory can still finish on a fresh deadline");
        assert_eq!(next.stop, None);
        assert_eq!(next.bytes, 13);
    }

    #[test]
    fn disk_usage_finishes_across_slices_without_recounting_entries() {
        let dir = tempfile::tempdir().unwrap();
        let family = FamilyId::from_digest(Digest128::of(b"sliced disk use"));
        let tmp = dir.path().join("tmp");
        fs::create_dir(&tmp).unwrap();
        for n in 1..=12 {
            fs::write(tmp.join(n.to_string()), vec![0; n]).unwrap();
        }
        let start = Instant::now();
        let later = start + Duration::from_secs(1);
        let deadline = start + Duration::from_secs(60);
        let mut cursor = DiskUsageContinuation::default();
        let mut slice = |previous, started_at, deadline| {
            measure_disk_usage_slice(
                dir.path(),
                family,
                previous,
                5,
                started_at,
                deadline,
                &mut cursor,
            )
        };
        let first = slice(None, start, deadline).unwrap();
        assert_eq!(first.stop, Some(DiskUsageStop::EntryCap));
        assert_eq!(first.examined, 5);
        let expired = slice(Some(first), later, Instant::now()).unwrap();
        assert_eq!(expired.stop, Some(DiskUsageStop::Deadline));

        let second = slice(Some(expired), later, deadline).unwrap();
        assert_eq!(second.stop, Some(DiskUsageStop::EntryCap));
        assert_eq!(second.examined, 9);
        let third = slice(Some(second), later, deadline).unwrap();
        assert_eq!(third.stop, Some(DiskUsageStop::EntryCap));
        assert_eq!(third.examined, 13);
        let complete = slice(Some(third), later, deadline).unwrap();
        assert_eq!(complete.stop, None);
        assert_eq!(complete.examined, 13);
        assert_eq!(complete.bytes, 78);
        assert_eq!(complete.started_at, start);
        assert!(slice(Some(complete), later, deadline).is_none());
    }

    #[test]
    fn disk_usage_restarts_a_slice_when_the_publication_changes() {
        let dir = tempfile::tempdir().unwrap();
        let family = FamilyId::from_digest(Digest128::of(b"busy sliced disk use"));
        let layout = Layout::new(dir.path());
        fs::create_dir(layout.tmp_dir()).unwrap();
        for n in 0..5 {
            fs::write(layout.tmp_dir().join(n.to_string()), b"old").unwrap();
        }
        let write_manifest = |number| {
            let manifest = Manifest::new(
                Generation::new(number),
                0,
                SegmentId::new(1),
                vec![],
                vec![],
            );
            let bytes = record::encode(record::Kind::Manifest, family, number, &manifest.encode());
            fs::write(layout.manifest(manifest.generation()), &bytes).unwrap();
            bytes.len() as u64
        };
        write_manifest(1);
        let stamps = DirectoryStamps::read(&layout);
        let start = Instant::now();
        let deadline = start + Duration::from_secs(60);
        let mut cursor = DiskUsageContinuation::default();
        let mut slice = |previous, cap, started_at| {
            measure_with_stamps(
                &layout,
                family,
                previous,
                Scan::new(cap, started_at, deadline),
                stamps,
                &mut cursor,
            )
        };
        let first = slice(None, 4, start).unwrap();
        assert_eq!(first.stop, Some(DiskUsageStop::EntryCap));

        fs::remove_file(layout.manifest(Generation::new(1))).unwrap();
        let manifest_bytes = write_manifest(2);
        for n in 0..5 {
            fs::write(layout.tmp_dir().join(n.to_string()), b"updated").unwrap();
        }
        let restart = start + Duration::from_secs(1);
        let complete = slice(Some(first), 8, restart).unwrap();
        assert_eq!(complete.stop, None);
        assert_eq!(complete.bytes, manifest_bytes + 35);
        assert_eq!(complete.started_at, restart);
    }
}
