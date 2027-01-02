//! Gives back the disk space of retired checkouts and mostly unread segments.
//!
//! A publication retires the family's checkouts whose folder is gone, and
//! reclaims what no generation in use names. A family that nobody publishes
//! to gets neither, and a checkout whose folder still exists is never
//! retired by one. A daemon runs [`StorageUpkeep::run`] now and then for
//! both: it goes over the families in its storage folder, retires the
//! checkouts whose folder is gone or that nobody used for a while, reclaims
//! what nobody can read, and removes a family with no checkout left.
//!
//! A retired checkout loses nothing but time: its next use finds no
//! publication and builds one, from a sibling checkout when there is one.

use std::ffi::OsString;
use std::time::{Duration, SystemTime};

use aft_base::clock_pass::{begin_age_pass, Pass};
use aft_store::family::{StateRef, MARK_EVERY};

use super::*;
use crate::data_layer::bound_checkouts::{newest_bound_checkouts, root_kind, RootKind};
use crate::data_layer::refresh_memory::GROWTH_FILE;
use crate::path_identity::{canonicalize_normalized, normalize_path};

mod clean;
mod unread;

#[derive(Default)]
pub struct VectorCleanup {
    pub bytes: u64,
    pub kept: Vec<String>,
}

/// Retire the vector-only segments FastEmbed produced, without changing any
/// checkout state. An unrecognized vector revision is not proof of its backend.
pub fn clean_local_vectors(storage: &Path, yes: bool) -> VectorCleanup {
    let data = storage.join("data");
    let mut report = VectorCleanup::default();
    match cleanup_metadata(&data) {
        Ok(Some(metadata)) if metadata.is_dir() => {}
        Ok(None) => return report,
        Ok(Some(_)) => {
            report
                .kept
                .push(format!("{} is not a directory", data.display()));
            return report;
        }
        Err(error) => {
            report.kept.push(format!("{}: {error}", data.display()));
            return report;
        }
    }
    let mut error = None;
    for (name, id) in families_in(&data, &mut error) {
        let dir = data.join(&name);
        if let Err(reason) = clean_family_vectors(&dir, id, yes, &mut report.bytes) {
            report.kept.push(format!("index family {name}: {reason}"));
        }
    }
    report.kept.extend(error);
    report
}

fn clean_family_vectors(
    dir: &Path,
    id: FamilyId,
    yes: bool,
    bytes: &mut u64,
) -> Result<(), String> {
    let candidates = local_vector_files(dir, id)?;
    if !yes || candidates.is_empty() {
        *bytes += candidates.iter().map(|(_, len, _)| len).sum::<u64>();
        return Ok(());
    }
    // The writer and reclaimer also visit the family's states, locks and leases.
    // Do not hand them a family with a path that redirects outside the store.
    check_family_paths(dir).map_err(|error| error.to_string())?;
    let family = Family::open(dir, id).map_err(|error| error.to_string())?;
    let deadline = Instant::now() + Duration::from_millis(300);
    let mut writer = loop {
        if let Some(writer) = family.try_write().map_err(|error| error.to_string())? {
            break writer;
        }
        if Instant::now() >= deadline {
            return Err("the writer lock is busy; try again later".into());
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    if writer.has_live_build().map_err(|error| error.to_string())? {
        return Err("a checkout is building; try again later".into());
    }
    // Survey again under the writer lock: the files may have changed while waiting.
    let candidates = local_vector_files(dir, id)?;
    if candidates.is_empty() {
        return Ok(());
    }
    let remove_segments: Vec<_> = candidates
        .iter()
        .filter_map(|(id, _, _)| writer.base().segment(*id).is_some().then_some(*id))
        .collect();
    if !remove_segments.is_empty() {
        let publication = writer
            .publish(&Publication {
                remove_segments,
                ..Publication::default()
            })
            .map_err(|error| error.to_string())?;
        if publication.sync != aft_store::family::PublishSync::Synced {
            return Err("the new index generation could not be synced; try again later".into());
        }
    }
    // Use normal reclamation so leases protect every old reader. It also clears
    // files already due for upkeep; only count the FastEmbed files it actually freed.
    let reclaimed = writer.reclaim();
    let mut remaining = false;
    for (_, len, path) in candidates {
        match std::fs::symlink_metadata(path) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => *bytes += len,
            _ => remaining = true,
        }
    }
    let reclaimed = reclaimed.map_err(|error| error.to_string())?;
    if remaining {
        use aft_store::family::ReclaimOutcome;
        return Err(match reclaimed.outcome {
            ReclaimOutcome::Complete if reclaimed.failed_removals == 0 => {
                "some vectors are still in use; AFT removes them by itself later".into()
            }
            ReclaimOutcome::Complete => {
                "some vector files could not be removed; try again later".into()
            }
            outcome => format!("vector reclamation could not finish: {outcome:?}"),
        });
    }
    Ok(())
}

fn cleanup_metadata(path: &Path) -> std::io::Result<Option<std::fs::Metadata>> {
    use std::io::{Error, ErrorKind};
    match std::fs::symlink_metadata(path) {
        Ok(metadata) => {
            #[cfg(windows)]
            let reparse =
                std::os::windows::fs::MetadataExt::file_attributes(&metadata) & 0x400 != 0;
            #[cfg(not(windows))]
            let reparse = false;
            if metadata.is_symlink() || reparse {
                return Err(Error::other(format!(
                    "refusing to follow a link at {}",
                    path.display()
                )));
            }
            Ok(Some(metadata))
        }
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

fn check_family_paths(dir: &Path) -> std::io::Result<()> {
    let mut dirs = vec![dir.to_owned()];
    while let Some(dir) = dirs.pop() {
        if !cleanup_metadata(&dir)?.is_some_and(|metadata| metadata.is_dir()) {
            continue;
        }
        let entries = match std::fs::read_dir(&dir) {
            Ok(entries) => entries,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error),
        };
        for entry in entries {
            let path = entry?.path();
            if let Some(metadata) = cleanup_metadata(&path)? {
                if metadata.is_dir() {
                    dirs.push(path);
                } else if !metadata.is_file() {
                    return Err(std::io::Error::other(format!(
                        "{} is not a regular file",
                        path.display()
                    )));
                }
            }
        }
    }
    Ok(())
}

fn local_vector_files(
    dir: &Path,
    family: FamilyId,
) -> Result<Vec<(SegmentId, u64, PathBuf)>, String> {
    #[derive(serde::Deserialize)]
    struct Revision<'a> {
        backend: &'a str,
    }

    let segments = dir.join("segments");
    for path in [dir, &segments] {
        match cleanup_metadata(path).map_err(|error| error.to_string())? {
            Some(metadata) if metadata.is_dir() => {}
            None => return Ok(Vec::new()),
            _ => return Err(format!("{} is not a directory", path.display())),
        }
    }
    let known = known_sections();
    let cache = Arc::new(BlockCache::new(PASS_CACHE));
    let mut candidates = Vec::new();
    for entry in std::fs::read_dir(&segments).map_err(|error| error.to_string())? {
        let path = entry.map_err(|error| error.to_string())?.path();
        let Some(id) = path
            .file_name()
            .and_then(|name| name.to_str())
            .and_then(|name| name.strip_suffix(".seg"))
            .and_then(|number| number.parse::<u64>().ok())
            .map(SegmentId::new)
            .filter(|id| path == segments.join(format!("{id}.seg")))
        else {
            continue;
        };
        let Some(metadata) = cleanup_metadata(&path).map_err(|error| error.to_string())? else {
            continue;
        };
        if !metadata.is_file() {
            return Err(format!("{} is not a regular file", path.display()));
        }
        let segment = match Segment::open(&path, family, &known, Arc::clone(&cache)) {
            Ok(segment) => segment,
            Err(error) if matches!(error.kind(), aft_store::segment::ErrorKind::Io(io) if io.kind() == std::io::ErrorKind::NotFound) => {
                continue
            }
            Err(error) => return Err(error.to_string()),
        };
        let model = aft_store::vector::VectorSegment::read_model(&segment)
            .map_err(|error| error.to_string())?;
        let local = model.is_some_and(|model| {
            serde_json::from_str::<Revision<'_>>(&model.revision)
                .is_ok_and(|revision| revision.backend == "fastembed")
        });
        if local {
            if segment.id() != id || !segment.has_only_sections(aft_store::vector::KNOWN) {
                return Err(format!(
                    "{} is not a FastEmbed-only segment",
                    path.display()
                ));
            }
            candidates.push((id, metadata.len(), path));
        }
    }
    Ok(candidates)
}

/// How many families one pass reads segments from for cleaning. Manifest
/// checks and retirement still visit small and already surveyed families.
const SURVEYS_PER_PASS: usize = 16;

/// How long one pass runs before it leaves the rest to the next.
const PASS_TIME: Duration = Duration::from_secs(30);

/// The block cache a pass reads segments through. The one the checkouts
/// share would lose the blocks their queries read to segments nobody asked
/// about.
const PASS_CACHE: usize = 16 << 20;

/// When a family is looked at again whose segments could not be read, if
/// nothing is published there before. The failure may have been the disk's.
const DAMAGED_AGAIN: Duration = Duration::from_secs(24 * 60 * 60);

/// Give a first build time to publish and a leftover kept slot time to settle.
const LEFTOVER_AGE: Duration = Duration::from_secs(60 * 60);

/// What a pass must know from the daemon.
pub struct UpkeepRequest<'a> {
    /// The storage folder, whose `data` folder holds the families.
    pub storage: &'a Path,
    /// Folders with an open session, and those the user's `index.roots`
    /// setting keeps indexed without one. Their checkouts count as used now
    /// and are never retired. Checkouts bound in this process are added to
    /// them.
    pub in_use: &'a [PathBuf],
    /// How long a checkout stays without being used.
    pub keep_for: Duration,
    /// The same as the settings of the project in a folder have it, where
    /// they differ from `keep_for`.
    pub project_keep_for: &'a dyn Fn(&Path) -> Option<Duration>,
    pub now: SystemTime,
}

/// What a pass did.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct UpkeepReport {
    pub families: usize,
    /// Families another writer held, or changed while the pass looked at
    /// them. The next pass that comes to them tries again.
    pub busy: usize,
    /// Checkouts retired because their folder is gone.
    pub gone: usize,
    /// Checkouts retired because nobody used them.
    pub unused: usize,
    pub removed_families: usize,
    /// Old kept graph slots no checkout in the newest generation owns.
    pub orphaned_kept: usize,
    pub freed_bytes: u64,
    /// Families where at least one cleaning published.
    pub cleaned: usize,
    pub cleanings: usize,
    pub surveyed: usize,
    /// Checkout states read to learn what they need from the store.
    pub states_read: usize,
    pub bytes_written: u64,
    /// Upper bound charged to attempts that did not finish writing a segment.
    pub bytes_reserved: u64,
    pub write_limited: bool,
}

impl UpkeepReport {
    /// Whether the pass gave anything back.
    #[must_use]
    pub fn changed(&self) -> bool {
        self.gone + self.unused + self.removed_families + self.orphaned_kept + self.cleaned > 0
            || self.freed_bytes > 0
    }
}

/// Runs the passes, each going on where the one before stopped.
#[derive(Debug, Default)]
pub struct StorageUpkeep {
    /// The name of the family the next pass starts at.
    resume_at: Option<String>,
    no_cleaning: HashMap<PathBuf, clean::NoCleaning>,
    /// Families in which a generation holds nothing that nobody reads.
    all_read: HashMap<PathBuf, clean::NoCleaning>,
    /// Families in which a segment of a generation could not be read, so that
    /// nothing says what anybody reads from it.
    damaged: HashMap<PathBuf, clean::NoCleaning>,
    /// How many victims a family's next attempt may take, after a larger one
    /// used up a whole pass. Otherwise each pass would repeat that attempt.
    most_victims: HashMap<PathBuf, usize>,
    limits: clean::Limits,
}

/// How a pass left one family.
enum Visit {
    Done,
    Busy,
    Budget,
    DiskFull,
    /// The pass ran out of time before it knew what to do.
    Stopped,
}

struct CleaningPass {
    budget: clean::WriteBudget,
    surveyed: usize,
}

impl CleaningPass {
    fn new(limits: clean::Limits) -> Self {
        Self {
            budget: clean::WriteBudget::new(limits.max_written),
            surveyed: 0,
        }
    }
}

/// Checkouts no pass may retire.
struct InUse {
    ids: HashSet<CheckoutId>,
    /// The families that open folders read, by checkout.
    families: HashMap<CheckoutId, HashSet<OsString>>,
    /// Folders of repositories with an open session: every checkout in one
    /// is that session's.
    folders: Vec<PathBuf>,
    retire_unused: bool,
}

impl InUse {
    fn new(roots: &[PathBuf], retire_unused: bool) -> Self {
        let mut families = HashMap::<_, HashSet<_>>::new();
        let mut bound = Vec::new();
        for checkout in newest_bound_checkouts() {
            let root = checkout.root();
            // Only by the name it was opened with: another spelling of the
            // folder can lead to a different folder by now.
            if let Some(family) = checkout.checkout().family_dir().file_name() {
                families
                    .entry(checkout.checkout().checkout)
                    .or_default()
                    .insert(family.to_owned());
            }
            bound.push(root.to_path_buf());
        }
        let mut ids = HashSet::new();
        let mut folders = Vec::new();
        for root in roots.iter().chain(&bound) {
            let canonical = canonicalize_normalized(root);
            for spelling in [root, &normalize_path(root), &canonical] {
                ids.insert(checkout_id(spelling));
            }
            if root_kind(&canonical) == RootKind::Repositories {
                folders.push(canonical);
            }
        }
        Self {
            ids,
            families,
            folders,
            retire_unused,
        }
    }

    /// Whether the folder of `checkout` is open with another family than the
    /// one in `family`. A checkout is named by its folder, so the family that
    /// the folder had before (its history was deepened or replaced, or an
    /// update names shallow clones another way) holds the same name. The
    /// folder does not read that one any more, and it would otherwise stay
    /// for as long as the folder is in use.
    fn left(&self, checkout: CheckoutId, family: &Path) -> bool {
        self.families
            .get(&checkout)
            .is_some_and(|open| !family.file_name().is_some_and(|name| open.contains(name)))
    }

    fn holds(&self, root: Option<&Path>) -> bool {
        root.map(normalize_path)
            .is_some_and(|root| self.folders.iter().any(|folder| root.starts_with(folder)))
    }
}

/// A checkout a pass is about to retire.
struct Retiring {
    state: StateRef,
    root: Option<PathBuf>,
    /// Whether its folder is gone; it is unused otherwise.
    gone: bool,
}

impl StorageUpkeep {
    /// Runs just the cleaner, with fresh budgets until it stops making
    /// progress. The measurement tool must reject live storage first.
    #[doc(hidden)]
    pub fn measure_cleaning_on_copy(
        dir: &Path,
        mut print: impl FnMut(&str),
    ) -> Result<String, DataError> {
        let id = dir
            .file_name()
            .and_then(|name| name.to_str())
            .and_then(Digest128::from_hex)
            .map(FamilyId::from_digest)
            .ok_or_else(|| {
                DataError::Store("the copy must keep the original family directory name".into())
            })?;
        let family = Family::open(dir, id).map_err(DataError::store)?;
        family.check_formats().map_err(DataError::store)?;
        let layer = DataLayer::new(PASS_CACHE, 1);
        let mut upkeep = Self::default();
        let now = SystemTime::now();
        loop {
            let snapshot = family.snapshot().map_err(DataError::store)?;
            if snapshot.skipped_manifests() != 0 || snapshot.manifest().checkouts().is_empty() {
                return Err(DataError::Store(
                    "the family copy has no usable named checkout".into(),
                ));
            }
            let deadline = Instant::now() + PASS_TIME;
            let stop = || Instant::now() >= deadline || checkpoint().is_err();
            let mut pass = CleaningPass::new(upkeep.limits);
            let mut steps = 0;
            let outcome = upkeep.clean_steps(&family, snapshot, &layer, now, deadline, &stop, &mut pass, |cleaned, started| {
                steps += 1;
                print(&format!(
                    "victims={:?}; bytes before={}; after={}; freed={}; written={}; reclaimed={}; time={:.0}ms",
                    cleaned.victims, cleaned.bytes_before, cleaned.bytes_after,
                    cleaned.bytes_before - cleaned.bytes_after,
                    cleaned.bytes_written, cleaned.reclaimed, elapsed_ms(started)
                ));
            })?;
            print(&format!(
                "pass: written={}; reserved={}; limit={}",
                pass.budget.written, pass.budget.reserved, upkeep.limits.max_written
            ));
            match outcome {
                Visit::Budget | Visit::Stopped if steps > 0 && checkpoint().is_ok() => continue,
                Visit::Done => return Ok("nothing else worth cleaning within the limits".into()),
                Visit::Busy => return Ok("family busy or generation changed".into()),
                Visit::Stopped => return Ok("stopped before the next publication".into()),
                Visit::Budget => return Ok("write budget did not fit another cleaning".into()),
                Visit::DiskFull => return Ok("stopped: disk full".into()),
            }
        }
    }

    /// Runs one pass, unless the job it runs in is cancelled, and logs what
    /// it gave back. Never waits for another writer.
    pub fn run(&mut self, request: &UpkeepRequest<'_>) -> UpkeepReport {
        let deadline = Instant::now() + PASS_TIME;
        let report = self.run_checked_on(&crate::data_layer::runtime::layer(), request, deadline);
        if report.changed() || report.surveyed > 0 || report.states_read > 0 || report.write_limited
        {
            tracing::info!(
                gone = report.gone,
                unused = report.unused,
                removed_families = report.removed_families,
                orphaned_kept = report.orphaned_kept,
                families = report.families,
                surveyed = report.surveyed,
                states_read = report.states_read,
                busy = report.busy,
                cleanings = report.cleanings,
                bytes_reclaimed = report.freed_bytes,
                bytes_written = report.bytes_written,
                bytes_reserved = report.bytes_reserved,
                write_limit = self.limits.max_written,
                write_limited = report.write_limited,
                "index storage upkeep pass"
            );
        }
        report
    }

    fn run_checked_on(
        &mut self,
        layer: &DataLayer,
        request: &UpkeepRequest<'_>,
        deadline: Instant,
    ) -> UpkeepReport {
        let pass = Pass::IndexStorage;
        let clock = begin_age_pass(request.storage, pass, request.now);
        let mut error = clock
            .error
            .map(|error| format!("could not check or save the upkeep clock: {error}"));
        let report = if clock.may_delete {
            self.run_on(
                layer,
                request,
                deadline,
                clock.may_retire_unused_indexes,
                &mut error,
            )
        } else {
            UpkeepReport::default()
        };
        if let Some(error) = error {
            pass.failed(error);
        } else if clock.may_delete {
            pass.succeeded(request.now);
        }
        report
    }

    fn run_on(
        &mut self,
        layer: &DataLayer,
        request: &UpkeepRequest<'_>,
        deadline: Instant,
        retire_unused: bool,
        error: &mut Option<String>,
    ) -> UpkeepReport {
        let mut report = UpkeepReport::default();
        let states_read = layer.facts.states_read();
        let data = request.storage.join("data");
        let families = families_in(&data, error);
        if error.is_none() {
            let names = families
                .iter()
                .map(|(name, _)| name.as_str())
                .collect::<Vec<_>>();
            layer.facts.keep_families(&data, &names);
        }
        if families.is_empty() {
            return report;
        }
        let in_use = InUse::new(request.in_use, retire_unused);
        let stop = || Instant::now() >= deadline || checkpoint().is_err();
        let mut place = match &self.resume_at {
            Some(name) => families.partition_point(|(family, _)| family < name),
            // A daemon that is restarted often still comes to every family.
            None => hours_since_epoch(request.now),
        } % families.len();
        let mut cleaning = CleaningPass::new(self.limits);
        // The first family that came when others had used part of the budget
        // and didn't get by with the rest. It starts the next pass with all of
        // it. One that used up a whole budget itself waits for its next turn.
        let mut short = None;
        while report.families < families.len() && cleaning.surveyed < SURVEYS_PER_PASS && !stop() {
            let (name, id) = &families[place];
            let untouched = cleaning.budget.room() == self.limits.max_written;
            let next = (place + 1) % families.len();
            let visit = visit(
                self,
                layer,
                &data.join(name),
                *id,
                request,
                &in_use,
                deadline,
                &stop,
                &mut cleaning,
                &mut report,
            );
            match visit {
                Ok(Visit::Done) => {}
                Ok(Visit::Busy) => report.busy += 1,
                Ok(Visit::Budget) => {
                    report.write_limited = true;
                    if !untouched {
                        short.get_or_insert(place);
                    }
                }
                Ok(Visit::DiskFull) | Err(DataError::DiskFull | DataError::DiskFullWaiting) => {
                    self.resume_at = Some(families[next].0.clone());
                    break;
                }
                Ok(Visit::Stopped) => {
                    // One that takes a whole pass by itself must not keep
                    // the passes from the others.
                    let from = if report.families == 0 { next } else { place };
                    self.resume_at = Some(families[from].0.clone());
                    break;
                }
                // Such as a family a newer build wrote, which is refused
                // whole and left as it is.
                Err(failure) => {
                    error.get_or_insert_with(|| {
                        format!("left index family {name} as it is: {failure}")
                    });
                }
            }
            report.families += 1;
            place = next;
            self.resume_at = Some(families[place].0.clone());
            if cleaning.budget.exhausted() {
                report.write_limited = true;
                break;
            }
        }
        if let Some(place) = short {
            self.resume_at = Some(families[place].0.clone());
        }
        report.surveyed = cleaning.surveyed;
        report.states_read = layer.facts.states_read() - states_read;
        report.bytes_written = cleaning.budget.written;
        report.bytes_reserved = cleaning.budget.reserved;
        report
    }
}

fn hours_since_epoch(now: SystemTime) -> usize {
    now.duration_since(SystemTime::UNIX_EPOCH)
        .map_or(0, |since| {
            usize::try_from(since.as_secs() / 3600).unwrap_or(0)
        })
}

/// The families in the folder `data`, by name.
fn families_in(data: &Path, error: &mut Option<String>) -> Vec<(String, FamilyId)> {
    let mut failed = |failure: std::io::Error| {
        error.get_or_insert_with(|| format!("could not read {}: {failure}", data.display()));
    };
    let entries = match std::fs::read_dir(data) {
        Ok(entries) => entries,
        Err(failure) if failure.kind() == std::io::ErrorKind::NotFound => return Vec::new(),
        Err(failure) => {
            failed(failure);
            return Vec::new();
        }
    };
    let mut families = Vec::new();
    for entry in entries {
        let (entry, kind) = match entry.and_then(|entry| Ok((entry.file_type()?, entry))) {
            Ok((kind, entry)) => (entry, kind),
            Err(failure) => {
                failed(failure);
                continue;
            }
        };
        let Some((name, id)) = kind
            .is_dir()
            .then(|| {
                let name = entry.file_name().into_string().ok()?;
                let id = FamilyId::from_digest(Digest128::from_hex(&name)?);
                Some((name, id))
            })
            .flatten()
        else {
            continue;
        };
        families.push((name, id));
    }
    families.sort();
    families
}

/// Looks at one family and gives back what it can. Plan before taking the
/// writer, and apply the plan only if no other writer published meanwhile.
fn visit(
    upkeep: &mut StorageUpkeep,
    layer: &DataLayer,
    dir: &Path,
    id: FamilyId,
    request: &UpkeepRequest<'_>,
    in_use: &InUse,
    deadline: Instant,
    stop: &dyn Fn() -> bool,
    cleaning: &mut CleaningPass,
    report: &mut UpkeepReport,
) -> Result<Visit, DataError> {
    let changed_at = std::fs::metadata(dir).and_then(|dir| dir.modified());
    let family = Family::open(dir, id).map_err(DataError::store)?;
    family.check_formats().map_err(DataError::store)?;
    let snapshot = family.snapshot().map_err(DataError::store)?;
    let newest = snapshot.manifest();
    if snapshot.generation() == aft_store::ids::Generation::EMPTY {
        let settled = changed_at.is_ok_and(|at| {
            request
                .now
                .duration_since(at)
                .is_ok_and(|age| age >= LEFTOVER_AGE)
        });
        // With a manifest nobody can read, the family is damaged, not empty.
        if snapshot.skipped_manifests() != 0 || !settled {
            return Ok(Visit::Done);
        }
    }
    // What each checkout reads is asked first. Its answer also names the
    // checkout's folder, and a pass that runs out of time here goes on with
    // the states that are left the next time.
    let cache = Arc::new(BlockCache::new(PASS_CACHE));
    let looked_at = unread::Family {
        layer,
        dir,
        snapshot: &snapshot,
        stop,
    };
    let now = request.now;
    if upkeep
        .damaged
        .get(dir)
        .is_some_and(|memo| memo.holds(snapshot.generation(), now))
    {
        return Ok(Visit::Done);
    }
    match looked_at.learn(&cache) {
        Ok(true) => {}
        Ok(false) => return Ok(Visit::Stopped),
        Err(error) => {
            upkeep.remember_damaged(&looked_at, id, now, &error);
            return Err(error);
        }
    }
    let Some(retiring) = to_retire(layer, &family, &snapshot, request, in_use, stop)? else {
        return Ok(Visit::Stopped);
    };
    family.forget_unnamed_used(newest, request.keep_for, request.now);
    let empty = newest.checkouts().is_empty();
    let all_read = upkeep
        .all_read
        .get(dir)
        .is_some_and(|memo| memo.holds(snapshot.generation(), now));
    // Publications of changes leave behind what they cannot tell to be
    // unread, and nothing but a pass gives that back.
    let remove_segments = if newest.segments().is_empty() || (all_read && retiring.is_empty()) {
        Vec::new()
    } else {
        match looked_at.unread(&retiring, upkeep.limits, &cache) {
            Err(error) => {
                upkeep.remember_damaged(&looked_at, id, now, &error);
                return Err(error);
            }
            Ok(unread::Unread::Stopped) => return Ok(Visit::Stopped),
            Ok(unread::Unread::Found {
                segments,
                look_again_at,
                settled,
            }) => {
                if settled && segments.is_empty() && retiring.is_empty() {
                    upkeep.all_read.insert(
                        dir.to_path_buf(),
                        clean::NoCleaning {
                            generation: snapshot.generation(),
                            retry_at: look_again_at,
                        },
                    );
                }
                segments
            }
        }
    };
    let publishes = !retiring.is_empty() || !remove_segments.is_empty();
    let older = family
        .holds_older_generations(newest)
        .map_err(DataError::store)?;
    let cutoff = request.now.checked_sub(LEFTOVER_AGE);
    let orphaned_candidates = cutoff
        .filter(|_| !empty && snapshot.skipped_manifests() == 0)
        .map_or_else(HashSet::new, |cutoff| {
            kept_graph::orphan_candidates(&family, newest, cutoff, stop)
        });
    let snapshot = if publishes || empty || older || !orphaned_candidates.is_empty() {
        if publishes
            && (clean::build_running(layer, dir)
                || family.has_live_build().map_err(DataError::store)?)
        {
            return Ok(Visit::Busy);
        }
        if stop() {
            return Ok(Visit::Stopped);
        }

        let Some(mut session) = family.try_write().map_err(DataError::store)? else {
            return Ok(Visit::Busy);
        };
        let mut generation = session.base().generation();
        let mut sync = aft_store::family::PublishSync::Synced;
        if publishes {
            // A checkout used since is marked, so ask again now that nothing
            // else can publish.
            if session.has_live_build().map_err(DataError::store)?
                || clean::build_running(layer, dir)
                || generation != snapshot.generation()
                || !retiring
                    .iter()
                    .all(|checkout| still_retires(&family, checkout, request))
            {
                return Ok(Visit::Busy);
            }
            let outcome = session
                .publish(&Publication {
                    remove_segments,
                    retire_checkouts: retiring.iter().map(|gone| gone.state.checkout).collect(),
                    ..Publication::default()
                })
                .map_err(DataError::store)?;
            generation = outcome.generation;
            sync = outcome.sync;
            for checkout in &retiring {
                kept_graph::remove_checkout(&family, checkout.state.checkout);
                family.forget_used(checkout.state.checkout);
                if checkout.gone {
                    report.gone += 1;
                } else {
                    report.unused += 1;
                }
            }
        }
        if sync != aft_store::family::PublishSync::Synced {
            return Ok(if sync == aft_store::family::PublishSync::DiskFull {
                Visit::DiskFull
            } else {
                Visit::Busy
            });
        }
        if let Some(cutoff) = cutoff.filter(|_| !orphaned_candidates.is_empty()) {
            if !family
                .has_manifest_above(generation)
                .map_err(DataError::store)?
            {
                report.orphaned_kept +=
                    kept_graph::prune_orphans(&family, &session, orphaned_candidates, cutoff, stop);
            }
        }
        if !publishes && !empty && !older {
            snapshot
        } else {
            // This pass's lease and those of idle checkouts bound here would keep
            // everything the older generations name.
            drop(snapshot);
            crate::data_layer::runtime::release_older_generations(dir, generation);
            let reclaimed = session.reclaim().map_err(DataError::store)?;
            report.freed_bytes += reclaimed.freed_bytes;
            if reclaimed.outcome == aft_store::family::ReclaimOutcome::WaitingForSpace {
                return Ok(Visit::DiskFull);
            }
            if session.base().checkouts().is_empty() && layer.bound_in(dir).is_empty() {
                if let Some(bytes) = session
                    .remove_family(&[GROWTH_FILE])
                    .map_err(DataError::store)?
                {
                    report.freed_bytes += bytes;
                    report.removed_families += 1;
                    upkeep.no_cleaning.remove(dir);
                    upkeep.all_read.remove(dir);
                    upkeep.damaged.remove(dir);
                    layer.facts.forget(dir);
                    upkeep.most_victims.remove(dir);
                }
                return Ok(Visit::Done);
            }
            if session.base().checkouts().is_empty() {
                return Ok(Visit::Done);
            }
            // Retirement does not need the cleaner to succeed. Let go of the
            // writer before surveying the new generation so builds can proceed.
            drop(session);
            family.snapshot().map_err(DataError::store)?
        }
    } else {
        snapshot
    };
    let mut cleaned_family = false;
    let result = upkeep.clean_steps(
        &family,
        snapshot,
        layer,
        request.now,
        deadline,
        stop,
        cleaning,
        |cleaned, started| {
            cleaned_family = true;
            report.cleanings += 1;
            report.freed_bytes += cleaned.reclaimed;
            log_cleaned(id, cleaned, started);
        },
    );
    report.cleaned += usize::from(cleaned_family);
    result
}

impl StorageUpkeep {
    fn clean_steps(
        &mut self,
        family: &Family,
        mut snapshot: Snapshot,
        layer: &DataLayer,
        now: SystemTime,
        deadline: Instant,
        stop: &dyn Fn() -> bool,
        pass: &mut CleaningPass,
        mut published: impl FnMut(&clean::Cleaned, Instant),
    ) -> Result<Visit, DataError> {
        let dir = family.dir();
        let id = family.id();
        let mut surveyed = false;
        loop {
            let started = Instant::now();
            let generation = snapshot.generation();
            if stop() {
                return Ok(Visit::Stopped);
            }
            if snapshot.manifest().checkouts().is_empty()
                || snapshot.skipped_manifests() != 0
                || !clean::could_free_enough(&snapshot, self.limits)
                || self
                    .no_cleaning
                    .get(dir)
                    .is_some_and(|memo| memo.holds(generation, now))
            {
                return Ok(Visit::Done);
            }
            if pass.budget.exhausted() {
                return Ok(Visit::Budget);
            }
            if clean::build_running(layer, dir)
                || family.has_live_build().map_err(DataError::store)?
            {
                return Ok(Visit::Busy);
            }
            if !surveyed {
                pass.surveyed += 1;
                surveyed = true;
            }
            let room = pass.budget.room();
            let most_victims = self.most_victims.get(dir).copied().unwrap_or(usize::MAX);
            let plan = match clean::survey(
                &snapshot,
                layer,
                dir,
                self.limits,
                room,
                most_victims,
                now,
                stop,
            ) {
                Ok(clean::Survey::Ready(plan)) => plan,
                Ok(clean::Survey::Empty(retry_at)) => {
                    self.remember_cleaning(dir, generation, retry_at);
                    return Ok(Visit::Done);
                }
                Ok(clean::Survey::Budget) => return Ok(Visit::Budget),
                Ok(clean::Survey::Stopped) => return Ok(Visit::Stopped),
                Err(error) => {
                    log_cleaning_skipped(
                        id,
                        "source segments or checkout states could not be verified",
                    );
                    if !matches!(error, DataError::DiskFull | DataError::DiskFullWaiting) {
                        self.remember_cleaning(dir, generation, None);
                    }
                    return Err(error);
                }
            };
            match plan.publish(family, snapshot, layer, &mut pass.budget, deadline, stop) {
                Ok(clean::Written::Cleaned(cleaned)) => {
                    self.most_victims.remove(dir);
                    published(&cleaned, started);
                    if !cleaned.may_continue {
                        return Ok(Visit::DiskFull);
                    }
                    snapshot = family.snapshot().map_err(DataError::store)?;
                    if snapshot.generation() != cleaned.generation {
                        return Ok(Visit::Busy);
                    }
                }
                Ok(clean::Written::Busy) => return Ok(Visit::Busy),
                Ok(clean::Written::Stopped) => return Ok(Visit::Stopped),
                Ok(clean::Written::Budget) => return Ok(Visit::Budget),
                Ok(clean::Written::TooMany(left)) => {
                    self.most_victims.insert(dir.to_path_buf(), left);
                    return Ok(Visit::Budget);
                }
                Ok(clean::Written::TooLarge) => {
                    if room < self.limits.max_written {
                        return Ok(Visit::Budget);
                    }
                    self.remember_cleaning(dir, generation, None);
                    return Ok(Visit::Done);
                }
                Err(error) => {
                    log_cleaning_skipped(id, "replacement could not be written or verified");
                    if !matches!(error, DataError::DiskFull | DataError::DiskFullWaiting) {
                        self.remember_cleaning(dir, generation, None);
                    }
                    return Err(error);
                }
            }
        }
    }

    /// After `error` kept a pass from learning what the checkouts of a
    /// family read: the next ones leave it alone for a while.
    fn remember_damaged(
        &mut self,
        family: &unread::Family<'_>,
        id: FamilyId,
        now: SystemTime,
        error: &DataError,
    ) {
        if !matches!(error, DataError::Store(_) | DataError::Damaged(_)) {
            return;
        }
        log_cleaning_skipped(
            id,
            "source segments or checkout states could not be verified",
        );
        self.damaged.insert(
            family.dir.to_path_buf(),
            clean::NoCleaning {
                generation: family.snapshot.generation(),
                retry_at: Some(clean::unix_ms(now + DAMAGED_AGAIN)),
            },
        );
    }

    fn remember_cleaning(
        &mut self,
        dir: &Path,
        generation: aft_store::ids::Generation,
        retry_at: Option<u64>,
    ) {
        self.no_cleaning.insert(
            dir.to_path_buf(),
            clean::NoCleaning {
                generation,
                retry_at,
            },
        );
    }
}

fn log_cleaned(id: FamilyId, cleaned: &clean::Cleaned, started: Instant) {
    tracing::info!(
        family = %id.digest(), generation = %cleaned.generation, victims = cleaned.victims.len(),
        bytes_before = cleaned.bytes_before, bytes_after = cleaned.bytes_after,
        bytes_written = cleaned.bytes_written, bytes_reclaimed = cleaned.reclaimed,
        elapsed_ms = elapsed_ms(started), "index storage cleaned mostly unread segments"
    );
}

fn log_cleaning_skipped(id: FamilyId, reason: &str) {
    tracing::info!(family = %id.digest(), cleaning_skipped = reason, "index storage left segments unchanged");
}

/// The checkouts of `snapshot` whose folder is gone or that nobody used for
/// long enough; `None` when the pass was stopped. A checkout with no mark
/// gets one: it was published by a build that made none, and counts as used
/// now.
fn to_retire(
    layer: &DataLayer,
    family: &Family,
    snapshot: &Snapshot,
    request: &UpkeepRequest<'_>,
    in_use: &InUse,
    stop: &dyn Fn() -> bool,
) -> Result<Option<Vec<Retiring>>, DataError> {
    let mut retiring = Vec::new();
    let mut unreadable = false;
    for state in snapshot.manifest().checkouts() {
        if stop() {
            return Ok(None);
        }
        // A mark that cannot be written is missing the next time, too, and
        // then the checkout counts as used again.
        let note_used = || {
            let _ = family.note_used(state.checkout, request.now);
        };
        let left = in_use.left(state.checkout, family.dir());
        if !left && in_use.ids.contains(&state.checkout) {
            note_used();
            continue;
        }
        let root = match layer.facts.get(family.dir(), state) {
            Some(state_facts::Fact::Reads(facts)) => facts.root.clone(),
            // An older layout or damaged. It names no root, and nothing
            // says which segments it reads.
            Some(state_facts::Fact::Unreadable) => {
                unreadable = true;
                continue;
            }
            // The checkout published since this pass read the states, which
            // replaced what was known of the older one. So it is in use.
            None => continue,
        };
        if !left && in_use.holds(root.as_deref()) {
            note_used();
            continue;
        }
        let checkout = Retiring {
            state: *state,
            gone: root.as_deref().is_some_and(folder_is_gone),
            root,
        };
        if !checkout.gone
            && family
                .last_used(state)
                .is_none_or(|at| request.now.duration_since(at).is_err())
        {
            note_used();
        } else if (checkout.gone || in_use.retire_unused)
            && still_retires(family, &checkout, request)
        {
            retiring.push(checkout);
        }
    }
    if unreadable {
        // Every segment stays for the state nobody can read, so an unused
        // checkout would lose its publication and free nothing.
        retiring.retain(|checkout| checkout.gone);
    }
    Ok(Some(retiring))
}

fn still_retires(family: &Family, checkout: &Retiring, request: &UpkeepRequest<'_>) -> bool {
    if checkout.gone {
        return checkout.root.as_deref().is_some_and(folder_is_gone);
    }
    let Some(age) = family
        .last_used(&checkout.state)
        .and_then(|at| request.now.duration_since(at).ok())
    else {
        return false;
    };
    // The last use may be this much younger than the mark it found.
    if age <= MARK_EVERY {
        return false;
    }
    let keep_for = checkout
        .root
        .as_deref()
        .and_then(request.project_keep_for)
        .unwrap_or(request.keep_for);
    age - MARK_EVERY > keep_for
}

/// When a checkout's mark was last renewed, so that a use looks at the file
/// at most once in [`MARK_EVERY`].
#[derive(Debug, Default)]
pub(super) struct UseMark(std::sync::atomic::AtomicU64);

impl UseMark {
    /// Marks `checkout` as used now unless its mark is recent. Best effort:
    /// a checkout whose mark cannot be written is retired early at worst,
    /// and built again.
    pub(super) fn note(&self, family: &Family, checkout: CheckoutId) {
        use std::sync::atomic::Ordering::Relaxed;
        let seconds = |at: SystemTime| {
            at.duration_since(SystemTime::UNIX_EPOCH)
                .map_or(0, |since| since.as_secs())
        };
        let now = SystemTime::now();
        let marked = self.0.load(Relaxed);
        if seconds(now).abs_diff(marked) < MARK_EVERY.as_secs()
            // Of several uses at once, one renews the mark.
            || self
                .0
                .compare_exchange(marked, seconds(now), Relaxed, Relaxed)
                .is_err()
        {
            return;
        }
        if let Ok(at) = family.note_used(checkout, now) {
            self.0.store(seconds(at), Relaxed);
        }
    }
}

impl Checkout {
    /// Records that this checkout is used now.
    pub(super) fn note_used(&self) {
        self.used.note(&self.family, self.checkout);
    }

    /// Whether a publication of this checkout is served.
    pub(super) fn serves(&self) -> bool {
        self.live
            .read()
            .expect("no panics while holding it")
            .published
            .is_some()
    }

    /// Whether the newest generation no longer names this checkout while it
    /// serves an older one that does: an upkeep pass retired it. Its changes
    /// cannot be published then, only built.
    pub(crate) fn was_retired(&self) -> bool {
        self.serves()
            && self
                .family
                .newest_generation()
                .is_ok_and(|newest| self.generations_behind(newest) > 0)
            && !self.family.has_publication(self.checkout)
    }
}

/// A checkout's id: its root folder as the platform spells it.
pub(super) fn checkout_id(root: &Path) -> CheckoutId {
    CheckoutId::from_digest(Digest128::of(root.as_os_str().as_encoded_bytes()))
}

#[cfg(test)]
mod tests;
