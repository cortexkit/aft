//! A checkout's one earlier graph, projected or linked from the family
//! while its source snapshot is leased. Queries only read graphs installed in the
//! family, where the normal snapshot lease protects them.
//!
//! The copy helps a checkout that goes back to its previous state, as a
//! branch switched back does. A checkout that only workers use moves forward,
//! so none is kept for it.

use super::fold::GraphProjection;
use super::refresh::RefreshWork;
use super::*;
use crate::data_layer::content;
use aft_store::family::{Manifest, StateRef, WriteSession};
use aft_store::segment::{SegmentMeta, SegmentWriter, FORMAT_VERSION};
use aft_store::WriterIncarnation;
use flate2::{read::ZlibDecoder, write::ZlibEncoder, Compression};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::time::SystemTime;

const GRAPH: &str = "graph.seg";
const MANIFEST: &str = "manifest";
const MAGIC: [u8; 8] = *b"AFTKEPT\x01";
const MAX_STATE_BYTES: usize = 256 << 20;

#[cfg(test)]
mod tests;

struct Slot {
    dir: PathBuf,
    pending: PathBuf,
    lock: File,
}

impl Drop for Slot {
    fn drop(&mut self) {
        // Closing the file is not enough: a program that AFT starts meanwhile
        // has a copy of it until it runs, and the lock lives as long as any
        // copy. The next user would find the slot taken and go without the
        // kept graph.
        let _ = self.lock.unlock();
    }
}

impl Slot {
    fn lock(parent: &Path, name: &str) -> io::Result<Option<Self>> {
        let lock = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(parent.join(format!("{name}.lock")))?;
        match lock.try_lock() {
            Ok(()) => Ok(Some(Self {
                dir: parent.join(name),
                pending: parent.join(format!("{name}.pending")),
                lock,
            })),
            Err(fs::TryLockError::WouldBlock) => Ok(None),
            Err(fs::TryLockError::Error(error)) => Err(error),
        }
    }

    fn remove(&self) -> io::Result<()> {
        remove_if_present(&self.dir)?;
        remove_if_present(&self.pending)
    }

    fn open_segment(&self, family: &Family) -> Result<Segment, aft_store::segment::SegmentError> {
        Segment::open(
            &self.dir.join(GRAPH),
            family.id(),
            &known_sections(),
            Arc::new(BlockCache::new(16 << 20)),
        )
    }

    fn replace(&self, family: &Family, published: &Published) -> Result<(), DataError> {
        self.replace_with(family, published, |source, target| {
            fs::hard_link(source, target)
        })
    }

    fn replace_with(
        &self,
        family: &Family,
        published: &Published,
        link: impl FnOnce(&Path, &Path) -> io::Result<()>,
    ) -> Result<(), DataError> {
        self.remove().map_err(DataError::store)?;
        fs::create_dir(&self.pending).map_err(DataError::store)?;
        let result = (|| {
            let graph = self.pending.join(GRAPH);
            let projection = GraphProjection::load(published)?;
            let linked = projection.exact_source().and_then(|source| {
                let len = published.snapshot().manifest().segment(source.id())?.len;
                // The snapshot pins the immutable source until this link
                // exists. Reclamation can then unlink either name alone.
                link(source.path(), &graph).ok()?;
                Some(len)
            });
            let len = if let Some(len) = linked {
                len
            } else {
                let mut writer = SegmentWriter::create(
                    &graph,
                    SegmentMeta {
                        family: family.id(),
                        segment: SegmentId::new(0),
                        incarnation: WriterIncarnation::new(
                            published.snapshot().generation().get(),
                        ),
                        created_unix_ms: 0,
                    },
                )
                .map_err(DataError::store)?;
                projection.write(&mut writer).map_err(DataError::store)?;
                writer.finish().map_err(DataError::store)?.len
            };
            write_manifest(&self.pending, &published.state, len).map_err(DataError::store)?;
            fs::rename(&self.pending, &self.dir).map_err(DataError::store)
        })();
        if result.is_err() {
            let _ = self.remove();
        }
        result
    }
}

fn remove_if_present(dir: &Path) -> io::Result<()> {
    match fs::remove_dir_all(dir) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        result => result,
    }
}

fn write_manifest(dir: &Path, state: &CheckoutState, graph_len: u64) -> io::Result<()> {
    let bytes = state.encode();
    let temporary = dir.join("manifest.tmp");
    let mut file = File::create_new(&temporary)?;
    file.write_all(&MAGIC)?;
    file.write_all(&FORMAT_VERSION.to_le_bytes())?;
    file.write_all(&graph_len.to_le_bytes())?;
    file.write_all(&(bytes.len() as u64).to_le_bytes())?;
    file.write_all(Digest128::of(&bytes).as_bytes())?;
    let mut compressed = ZlibEncoder::new(file, Compression::fast());
    compressed.write_all(&bytes)?;
    let file = compressed.finish()?;
    aft_store::sync::sync_all(&file, &temporary)?;
    drop(file);
    fs::rename(temporary, dir.join(MANIFEST))
}

fn read_manifest(dir: &Path) -> io::Result<(CheckoutState, String)> {
    let invalid = || io::Error::new(io::ErrorKind::InvalidData, "invalid kept call graph");
    let mut file = File::open(dir.join(MANIFEST))?;
    fn field<const N: usize>(file: &mut File) -> io::Result<[u8; N]> {
        let mut bytes = [0; N];
        file.read_exact(&mut bytes)?;
        Ok(bytes)
    }
    if field(&mut file)? != MAGIC || u16::from_le_bytes(field(&mut file)?) != FORMAT_VERSION {
        return Err(invalid());
    }
    let graph_len = u64::from_le_bytes(field(&mut file)?);
    let raw_len = u64::from_le_bytes(field(&mut file)?);
    let digest = Digest128::from_bytes(field(&mut file)?);
    if raw_len > MAX_STATE_BYTES as u64 || fs::metadata(dir.join(GRAPH))?.len() != graph_len {
        return Err(invalid());
    }
    let mut raw = vec![0; raw_len as usize];
    let mut compressed = ZlibDecoder::new(file);
    compressed.read_exact(&mut raw)?;
    if compressed.read(&mut [0; 1])? != 0 || Digest128::of(&raw) != digest {
        return Err(invalid());
    }
    let mut dependencies = content::GraphDependencies::default();
    let state = CheckoutState::decode_payload_with_paths(&raw, |path| dependencies.observe(path))
        .map_err(|_| invalid())?;
    let version = dependencies.validate(&state).ok_or_else(invalid)?;
    Ok((state, version))
}

fn keep_root(family: &Family) -> PathBuf {
    family.dir().join("kept")
}

pub(super) fn remove_checkout(family: &Family, checkout: CheckoutId) {
    let parent = keep_root(family);
    let name = checkout.to_string();
    if parent.join(&name).is_dir() || parent.join(format!("{name}.pending")).is_dir() {
        if let Ok(Some(slot)) = Slot::lock(&parent, &name) {
            let _ = slot.remove();
        }
    }
}

/// Finds leftover kept slots without taking the family writer during the scan.
pub(super) fn orphan_candidates(
    family: &Family,
    newest: &Manifest,
    cutoff: SystemTime,
    stop: &dyn Fn() -> bool,
) -> HashSet<CheckoutId> {
    let parent = keep_root(family);
    let mut candidates = HashSet::new();
    if !fs::symlink_metadata(&parent).is_ok_and(|metadata| metadata.is_dir()) {
        return candidates;
    }
    let Ok(entries) = fs::read_dir(parent) else {
        return candidates;
    };
    for entry in entries.flatten() {
        if stop() {
            break;
        }
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        let name = name.strip_suffix(".pending").unwrap_or(name);
        let Some(checkout) = Digest128::from_hex(name).map(CheckoutId::from_digest) else {
            continue;
        };
        if checkout.to_string() == name
            && newest.checkout(checkout).is_none()
            && entry.file_type().is_ok_and(|kind| kind.is_dir())
            && old_or_absent(&entry.path(), cutoff)
        {
            candidates.insert(checkout);
        }
    }
    candidates
}

/// The family writer keeps an orphan from becoming named while it is being
/// deleted. The slot lock excludes a restore or a save of the same graph.
pub(super) fn prune_orphans(
    family: &Family,
    writer: &WriteSession<'_>,
    candidates: HashSet<CheckoutId>,
    cutoff: SystemTime,
    stop: &dyn Fn() -> bool,
) -> usize {
    let parent = keep_root(family);
    if !fs::symlink_metadata(&parent).is_ok_and(|metadata| metadata.is_dir()) {
        return 0;
    }
    let mut removed = 0;
    for checkout in candidates {
        if stop() {
            break;
        }
        if writer.base().checkout(checkout).is_some() {
            continue;
        }
        if let Ok(Some(slot)) = Slot::lock(&parent, &checkout.to_string()) {
            // A save could have replaced the old directory since the survey.
            // Keep the lock file: another process may already have it open.
            if (slot.dir.is_dir() || slot.pending.is_dir())
                && old_or_absent(&slot.dir, cutoff)
                && old_or_absent(&slot.pending, cutoff)
                && slot.remove().is_ok()
            {
                removed += 1;
            }
        }
    }
    removed
}

fn old_or_absent(path: &Path, cutoff: SystemTime) -> bool {
    match fs::symlink_metadata(path) {
        Ok(metadata) => metadata.is_dir() && metadata.modified().is_ok_and(|at| at <= cutoff),
        Err(error) => error.kind() == io::ErrorKind::NotFound,
    }
}

/// Drops the copies before the disk-full policy samples the volume. A
/// restore holding one of the slots may still be reading its segment.
pub(super) fn evict(family: &Family) {
    let parent = keep_root(family);
    let Ok(entries) = fs::read_dir(&parent) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        let name = name.strip_suffix(".pending").unwrap_or(name);
        if name.len() == 32 && name.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            if let Ok(Some(slot)) = Slot::lock(&parent, name) {
                let _ = slot.remove();
            }
        }
    }
}

impl Checkout {
    /// Notes whether only workers use the checkout from now on.
    pub(in crate::data_layer) fn set_only_workers(&self, only_workers: bool) {
        self.only_workers
            .store(only_workers, std::sync::atomic::Ordering::SeqCst);
    }

    pub(super) fn adopt_at_bind(&self) -> Result<(), DataError> {
        self.adopt_newest()?;
        self.clean_kept_at_bind();
        Ok(())
    }

    fn clean_kept_at_bind(&self) {
        let parent = keep_root(&self.family);
        let name = self.checkout.to_string();
        let dir = parent.join(&name);
        if !dir.is_dir() && !parent.join(format!("{name}.pending")).is_dir() {
            return;
        }
        let Ok(Some(slot)) = Slot::lock(&parent, &name) else {
            return;
        };
        // A process copying a kept graph holds the lock. A staging
        // directory left after it exits was never installed as a complete set.
        let _ = remove_if_present(&slot.pending);
        if dir.is_dir()
            && (read_manifest(&dir).is_err() || slot.open_segment(&self.family).is_err())
        {
            let _ = slot.remove();
        }
    }

    pub(super) fn previous_for_keep(&self, before: Option<&StateRef>) -> Option<Arc<Published>> {
        self.live
            .read()
            .expect("no panics while holding it")
            .published
            .as_ref()
            .filter(|published| {
                published.graph_built
                    && published.snapshot().manifest().checkout(self.checkout) == before
            })
            .cloned()
    }

    pub(super) fn keep_after_publication(&self, previous: Arc<Published>, installed: StateRef) {
        if !previous.graph_built {
            return;
        }
        let dir = self.family.dir().to_path_buf();
        let id = self.family.id();
        let root = self.root.clone();
        let only_workers = self.only_workers.load(std::sync::atomic::Ordering::Acquire);
        let queued = super::super::owner_memory::track_detached_drop(Some(previous.owner.bytes()));
        let task = move || {
            let result = (|| {
                let family = Family::open(&dir, id).map_err(DataError::store)?;
                if only_workers {
                    // One kept while another session used the checkout.
                    remove_checkout(&family, installed.checkout);
                    return Ok(());
                }
                let parent = keep_root(&family);
                fs::create_dir_all(&parent).map_err(DataError::store)?;
                let Some(slot) = Slot::lock(&parent, &installed.checkout.to_string())
                    .map_err(DataError::store)?
                else {
                    return Ok(());
                };
                let is_current = || {
                    !folder_is_gone(&root)
                        && family.snapshot().is_ok_and(|snapshot| {
                            snapshot.manifest().checkout(installed.checkout) == Some(&installed)
                        })
                };
                if is_current() {
                    slot.replace(&family, &previous)?;
                    if !is_current() {
                        slot.remove().map_err(DataError::store)?;
                    }
                }
                Ok::<_, DataError>(())
            })();
            // The kept file is independent now. Reclaim the old mixed
            // segments after dropping the previous published snapshot.
            drop(previous);
            drop(queued);
            if let Ok(family) = Family::open(&dir, id) {
                if let Ok(Some(mut writer)) = family.try_write() {
                    let _ = writer.reclaim();
                }
            }
            if let Err(error) = result {
                crate::slog_warn!(
                    "could not keep earlier call graph: root={} {error}",
                    root.display()
                );
            }
        };
        if cfg!(test) || cfg!(feature = "test-hooks") {
            // Offline probes open the store in a fresh process for every step.
            task();
        } else {
            let _ = std::thread::Builder::new()
                .name("aft-kept-graph".into())
                .spawn(task);
        }
    }
}

/// Resolution depends on path membership and symlink targets even for paths
/// with no language. A content-only change to a path with no language, such as
/// a new stat-derived key for an unread file, needs no resolution refresh.
fn differing<'a>(
    before: &'a CheckoutState,
    after: &'a CheckoutState,
) -> impl Iterator<Item = &'a [u8]> {
    let mut before = before.paths().iter().peekable();
    let mut after = after.paths().iter().peekable();
    std::iter::from_fn(move || loop {
        match (before.peek(), after.peek()) {
            (Some(a), Some(b)) if a.path == b.path => {
                let changed = a.kind != b.kind
                    || a.link != b.link
                    || a.language != b.language
                    || (!a.language.is_empty() && a.content != b.content);
                let path = &before.next().unwrap().path;
                let _ = after.next();
                if changed {
                    return Some(path.as_slice());
                }
            }
            (Some(a), Some(b)) if a.path < b.path => {
                return Some(before.next().unwrap().path.as_slice());
            }
            (_, Some(_)) => return Some(after.next().unwrap().path.as_slice()),
            (Some(_), None) => return Some(before.next().unwrap().path.as_slice()),
            (None, None) => return None,
        }
    })
}

pub(super) enum Restore<'a> {
    Skipped,
    Applied(UpdateStats),
    Fallback(EngineUpdate, RefreshWork<'a>, Option<BuildReservation>),
}

impl Checkout {
    pub(super) fn try_kept_graph<'a>(
        &self,
        served: &Arc<Published>,
        guard: &'a RefreshMemory,
        building: Option<&mut DiskWrite<'_>>,
    ) -> Result<Restore<'a>, DataError> {
        // A kept graph is published at once.
        if self.own_turn_at().is_some() {
            return Ok(Restore::Skipped);
        }
        let parent = keep_root(&self.family);
        let name = self.checkout.to_string();
        if !parent.join(&name).is_dir() {
            return Ok(Restore::Skipped);
        }
        let Ok(Some(slot)) = Slot::lock(&parent, &name) else {
            return Ok(Restore::Skipped);
        };
        let (kept, graph_version) = match read_manifest(&slot.dir) {
            Ok(kept) => kept,
            Err(_) => {
                let _ = slot.remove();
                return Ok(Restore::Skipped);
            }
        };
        let (state, text, changes, covered) = {
            let live = self.live.read().expect("no panics while holding it");
            let (Some(state), Some(current)) = (&live.state, &live.published) else {
                return Ok(Restore::Skipped);
            };
            if !Arc::ptr_eq(current, served) || live.rescanning {
                return Ok(Restore::Skipped);
            }
            (
                Arc::clone(state),
                Arc::clone(&live.text),
                live.changes.clone(),
                live.sequence,
            )
        };
        // A missing parse is an extraction outcome, not a different key.
        // The kept graph already records that outcome for unchanged inputs.
        let paths: Vec<_> = differing(&kept, &state).map(<[u8]>::to_vec).collect();
        let from_published = differing(&served.state, &state).count();
        if paths.len() >= from_published
            || !state.skipped_directories().is_empty()
            || !kept.skipped_directories().is_empty()
        {
            return Ok(Restore::Skipped);
        }
        let reservation = if building.is_none() {
            let Some(reservation) = self.reserve_build() else {
                return Ok(Restore::Skipped);
            };
            Some(reservation)
        } else {
            None
        };
        self.clear_engine_for_build();
        let graph_path = slot.dir.join(GRAPH);
        let mut work = RefreshWork {
            guard: Some(guard),
            stats: UpdateStats {
                changed_paths: paths.len(),
                ..UpdateStats::default()
            },
            ..RefreshWork::default()
        };
        let restore = |attempt: &mut DiskWrite<'_>| {
            // Release the slot before the write attempt handles disk-full:
            // at that point the kept files can be the first to go.
            let slot = slot;
            // Another writer holds the store for a moment at a time, and
            // without the kept graph a whole build may follow, so wait for
            // it as a publication does.
            let mut writer = self.writer()?;
            if writer.base().checkout(self.checkout)
                != served.snapshot().manifest().checkout(self.checkout)
            {
                return Ok(KeptCommit::Skipped);
            }
            let segment = match slot.open_segment(&self.family).and_then(|segment| {
                segment.verify()?;
                Ok(segment)
            }) {
                Ok(segment) => Arc::new(segment),
                Err(_) => {
                    let _ = slot.remove();
                    return Ok(KeptCommit::Skipped);
                }
            };
            let snapshot = self.family.snapshot().map_err(DataError::store)?;
            let base = Arc::new(Published::open(
                self.root.clone(),
                served.identity.clone(),
                content::StateGraph::Current(graph_version),
                kept,
                vec![segment],
                snapshot,
                Arc::clone(&self.memory_epoch),
            )?);
            if !base.graph_built {
                drop(base);
                let _ = slot.remove();
                return Ok(KeptCommit::Skipped);
            }
            let mut budget = RefreshBudget::new(
                base.graph.parsed_files().count(),
                BTreeSet::new(),
                BTreeSet::new(),
            );
            if let Err(limit) = budget.check_changed(paths.len()) {
                return Ok(KeptCommit::Fallback(EngineUpdate::Cold(limit)));
            }
            let gaps = base
                .state
                .skipped_parses()
                .iter()
                .filter(|(path, _)| paths.binary_search(path).is_err())
                .map(|(path, reason)| (path.clone(), reason.clone()))
                .collect();
            let state = Arc::new(
                state
                    .as_ref()
                    .clone()
                    .with_skipped_parses(gaps)
                    .map_err(DataError::store)?,
            );
            let pending = if paths.is_empty() {
                BTreeMap::new()
            } else {
                let Some(pending) =
                    self.kept_changes(&base.state, &state, &changes, &paths, covered)?
                else {
                    return Ok(KeptCommit::Skipped);
                };
                pending
            };
            let mut engine = None;
            if !pending.is_empty() {
                work.stored = self.family_records().unwrap_or_default();
                let update = self.update_engine(
                    &mut engine,
                    &base,
                    &state,
                    &pending,
                    &mut budget,
                    &mut work,
                )?;
                match update {
                    EngineUpdate::Applied(_) => {}
                    // The ordinary refresh retries from the newly recorded
                    // state, outside the kept graph's transaction.
                    EngineUpdate::Rerecord(_) => return Ok(KeptCommit::Skipped),
                    fallback => return Ok(KeptCommit::Fallback(fallback)),
                }
            }
            let graph = writer.copy_segment(&graph_path).map_err(DataError::store)?;
            let mut delta = writer.create_segment().map_err(DataError::store)?;
            self.write_kept_text(delta.writer(), &text, &changes)?;
            let (state, fragments) = match &engine {
                Some(engine) => (
                    &engine.live.inputs.state,
                    write_kept_changes(delta.writer(), engine, &pending)?,
                ),
                None => (state.as_ref(), BTreeMap::new()),
            };
            let delta = writer.finish_segment(delta).map_err(DataError::store)?;
            let state = content::stamp_fragments(state.clone(), |record| {
                let path = std::str::from_utf8(&record.path).ok();
                path.and_then(|path| fragments.get(path))
                    .map(|key| key.digest())
                    .or_else(|| {
                        let old = base.state.position(&record.path)?;
                        let before = &base.state.paths()[old];
                        let removed = engine.as_ref().is_some_and(|engine| {
                            path.is_some_and(|path| engine.refreshed.removed.contains(path))
                        });
                        (!removed
                            && before.content == record.content
                            && before.language == record.language)
                            .then(|| base.state.fragment(old))
                            .flatten()
                    })
            })
            .map_err(DataError::store)?;
            let installed = writer
                .write_checkout_state(self.checkout, &state)
                .map_err(DataError::store)?;
            let reading = self.reading_after(
                &writer,
                &self.family.snapshot().map_err(DataError::store)?,
                &[graph, delta],
                self.checkout,
                &state,
                Graph::Current,
            )?;
            let unneeded = reading.unneeded;
            attempt.commit_delta(
                writer,
                &Publication {
                    add_segments: vec![graph, delta],
                    remove_segments: unneeded.segments,
                    states: vec![installed],
                    retire_checkouts: unneeded.checkouts,
                },
            )?;
            self.note_facts(installed, reading.facts);
            drop(engine);
            drop(base);
            let _ = slot.remove();
            let snapshot = self.family.snapshot().map_err(DataError::store)?;
            self.serve_new(snapshot, covered)?;
            Ok(KeptCommit::Published(installed))
        };
        let result = if let Some(attempt) = building {
            restore(attempt)
        } else {
            self.disk_write_attempt(WriteClass::Large, restore)
        }?;
        Ok(match result {
            KeptCommit::Skipped => Restore::Skipped,
            KeptCommit::Published(installed) => {
                crate::slog_info!(
                    "kept call graph used: root={} changed_from_kept={} changed_from_published={from_published}",
                    self.root.display(),
                    work.stats.changed_paths
                );
                self.keep_after_publication(Arc::clone(served), installed);
                Restore::Applied(UpdateStats {
                    published: true,
                    ..work.stats
                })
            }
            KeptCommit::Fallback(fallback) => Restore::Fallback(fallback, work, reservation),
        })
    }

    fn kept_changes(
        &self,
        base: &CheckoutState,
        state: &CheckoutState,
        served: &BTreeMap<Vec<u8>, Change>,
        paths: &[Vec<u8>],
        sequence: u64,
    ) -> Result<Option<BTreeMap<Vec<u8>, Change>>, DataError> {
        let missing: Vec<_> = paths
            .iter()
            .filter(|path| {
                !served.contains_key(*path)
                    && state
                        .get(path)
                        .is_some_and(|record| !record.language.is_empty())
            })
            .cloned()
            .collect();
        let mut read = if missing.is_empty() {
            HashMap::new()
        } else {
            let sink = ChangeSink::default();
            scan_paths(&self.root, &self.layer.policy, base, &missing, &sink)
                .map_err(|error| DataError::Scan(error.to_string()))?;
            sink.finish()
        };
        let mut changes = BTreeMap::new();
        for path in paths {
            if let Some(change) = served.get(path) {
                changes.insert(path.clone(), change.clone());
                continue;
            }
            let record = state.get(path).cloned();
            let content = match record.as_ref() {
                Some(record) if !record.language.is_empty() => {
                    let Some((_, bytes)) =
                        read.remove(path).filter(|(key, _)| *key == record.content)
                    else {
                        // The file changed again while we were reading it. Do
                        // not pair its new bytes with the captured state.
                        return Ok(None);
                    };
                    ChangeContent::recorded(record, bytes, true)
                }
                _ => ChangeContent::nothing(),
            };
            changes.insert(
                path.clone(),
                Change {
                    sequence,
                    record,
                    content,
                },
            );
        }
        Ok(Some(changes))
    }

    fn write_kept_text(
        &self,
        writer: &mut SegmentWriter,
        text: &TextOverlay,
        changes: &BTreeMap<Vec<u8>, Change>,
    ) -> Result<(), DataError> {
        let mut units = TextSectionsBuilder::new();
        if self.planes.text {
            let mut seen = HashSet::new();
            for (path, change) in changes {
                let Some(record) = change
                    .record
                    .as_ref()
                    .filter(|record| seen.insert(record.content))
                else {
                    continue;
                };
                let size = record.stat.size;
                match text.get(path) {
                    Some(OverlayEntry::Content(trigrams)) => {
                        units.add_indexed(record.content, size, trigrams)
                    }
                    Some(OverlayEntry::Unindexed) if record.kind == PathKind::Binary => {
                        units.add_unindexed(record.content, size, TextStatus::Binary);
                    }
                    Some(OverlayEntry::Unindexed)
                        if record.kind == PathKind::Large
                            || (record.kind == PathKind::Text
                                && size > self.layer.policy.max_indexed_len) =>
                    {
                        units.add_unindexed(record.content, size, TextStatus::Oversize);
                    }
                    _ => {}
                }
            }
        }
        units.write(writer).map_err(DataError::store)
    }
}

enum KeptCommit {
    Skipped,
    Published(StateRef),
    Fallback(EngineUpdate),
}

fn write_kept_changes(
    writer: &mut SegmentWriter,
    engine: &GraphEngine,
    changes: &BTreeMap<Vec<u8>, Change>,
) -> Result<BTreeMap<String, FragmentKey>, DataError> {
    let mut records = ContentSectionsBuilder::new();
    for change in changes.values() {
        let Some(record) = &change.record else {
            continue;
        };
        if let Extracted::Parse(_, stored)
        | Extracted::Config(stored)
        | Extracted::Markers(stored) = change.content.get()
        {
            records.add_encoded(
                content::record_key(record.content, &record.language),
                Arc::clone(stored),
            );
        }
    }
    let inputs = &engine.live.inputs;
    let no_records = HashMap::new();
    let mut sections = SectionsWriter::new(&inputs.state, &no_records, false, Some(records));
    for (file, refreshed) in engine.refreshed_fragments() {
        sections.add_refreshed(inputs, &file, &refreshed)?;
    }
    let failures = engine.published.graph.failures();
    if !failures.is_empty() {
        return Err(DataError::Damaged(format!(
            "reading the kept call graph failed: {}",
            failures.join("; ")
        )));
    }
    sections.finish(writer, None)
}
