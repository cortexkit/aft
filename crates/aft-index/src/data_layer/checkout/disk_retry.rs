use super::{BuildReport, Checkout, DataError, DeltaReport, Failure};
use crate::disk_full::VolumeSpace;
use aft_store::{
    family::{Family, Publication, PublishSync, WriteSession},
    ids::{FamilyId, Generation},
};
use serde::Serialize;
use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime};

const FIRST_WAIT: Duration = Duration::from_secs(5);
const MAX_WAIT: Duration = Duration::from_secs(30 * 60);
const MAX_GROWTH_BYTES: u64 = 1 << 30;

/// Disk-full retry classes. An edit publication uses much less scratch
/// space than a build, fold or vector fill, even in the same family store.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum WriteClass {
    Large,
    Small,
}

impl WriteClass {
    fn affected_by_failure(self) -> &'static [Self] {
        match self {
            Self::Large => &[Self::Large],
            Self::Small => &[Self::Small, Self::Large],
        }
    }
}

#[derive(Debug, Default)]
pub(super) struct DiskRetry(Mutex<State>);

#[derive(Default)]
struct Registry {
    entries: HashMap<(PathBuf, FamilyId), Arc<DiskRetry>>,
    sweep_at: usize,
}

static REGISTRY: OnceLock<Mutex<Registry>> = OnceLock::new();

impl DiskRetry {
    pub(super) fn for_family(family: &Family, root: &Path) -> Arc<Self> {
        Self::for_store(family, Some(root))
    }

    fn for_store(family: &Family, root: Option<&Path>) -> Arc<Self> {
        let path = family
            .dir()
            .canonicalize()
            .unwrap_or_else(|_| family.dir().to_path_buf());
        let mut registry = REGISTRY.get_or_init(Default::default).lock().unwrap();
        if registry.entries.len() >= registry.sweep_at {
            // A paused family keeps its entry across checkout eviction. A
            // healthy family with no remaining handles has nothing to keep.
            registry
                .entries
                .retain(|_, gate| Arc::strong_count(gate) > 1 || gate.paused());
            registry.sweep_at = registry.entries.len().saturating_mul(2).max(64);
        }
        let gate = registry.entries.entry((path, family.id())).or_default();
        // A paused gate can outlive every bound checkout for this family.
        if let Some(root) = root {
            gate.0.lock().unwrap().roots.insert(root.to_path_buf());
        }
        Arc::clone(gate)
    }

    fn record_success(&self, class: WriteClass) {
        let mut state = self.0.lock().unwrap();
        let class_state = state.class_mut(class);
        class_state.pause = None;
        class_state.retrying = None;
        class_state.failures = 0;
        class_state.recovery = class_state.recovery.wrapping_add(1);
    }

    fn paused(&self) -> bool {
        self.0
            .lock()
            .unwrap()
            .classes
            .iter()
            .any(|class| class.pause.is_some())
    }
}

#[derive(Debug, Serialize)]
pub struct PausedFamily {
    pub roots: Vec<String>,
    pub writes: Vec<PausedWrite>,
}

#[derive(Debug, Serialize)]
pub struct PausedWrite {
    pub class: WriteClass,
    pub since_ms: u64,
    pub retry: RetryCondition,
}

#[derive(Debug, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum RetryCondition {
    FreeSpaceGrowth {
        max_growth_bytes: u64,
        no_growth_after_ms: u64,
        no_sample_after_ms: u64,
    },
    Backoff {
        after_ms: u64,
    },
}

/// Report the currently paused write classes without opening stores, sampling
/// disks, changing the schedule, or binding any checkout.
pub fn paused_families() -> Vec<PausedFamily> {
    let Some(registry) = REGISTRY.get() else {
        return Vec::new();
    };
    let gates = registry
        .lock()
        .unwrap()
        .entries
        .values()
        .cloned()
        .collect::<Vec<_>>();
    let mut families = Vec::new();
    for gate in gates {
        let state = gate.0.lock().unwrap();
        let now = state.now();
        let wall = epoch_ms(SystemTime::now());
        let deadline_ms = |deadline: Instant| {
            if deadline >= now {
                wall.saturating_add(duration_ms(deadline.duration_since(now)))
            } else {
                wall.saturating_sub(duration_ms(now.duration_since(deadline)))
            }
        };
        let writes: Vec<_> = [WriteClass::Large, WriteClass::Small]
            .into_iter()
            .filter_map(|class| {
                let pause = state.class(class).pause.as_ref()?;
                let no_sample_after_ms = deadline_ms(pause.retry_without_sample_at);
                let retry = if pause.baseline.is_some() {
                    RetryCondition::FreeSpaceGrowth {
                        max_growth_bytes: MAX_GROWTH_BYTES,
                        no_growth_after_ms: deadline_ms(pause.retry_without_growth_at),
                        no_sample_after_ms,
                    }
                } else {
                    RetryCondition::Backoff {
                        after_ms: no_sample_after_ms,
                    }
                };
                Some(PausedWrite {
                    class,
                    since_ms: pause.since_ms,
                    retry,
                })
            })
            .collect();
        if !writes.is_empty() {
            families.push(PausedFamily {
                roots: state
                    .roots
                    .iter()
                    .map(|root| root.display().to_string())
                    .collect(),
                writes,
            });
        }
    }
    families.sort_by(|a, b| a.roots.cmp(&b.roots));
    families
}

fn duration_ms(duration: Duration) -> u64 {
    u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
}

fn epoch_ms(time: SystemTime) -> u64 {
    time.duration_since(SystemTime::UNIX_EPOCH)
        .map_or(0, duration_ms)
}

#[derive(Debug, Default)]
struct State {
    serial: u64,
    classes: [ClassState; 2],
    roots: BTreeSet<PathBuf>,
    #[cfg(test)]
    test_now: Option<Instant>,
}

impl State {
    fn class(&self, class: WriteClass) -> &ClassState {
        &self.classes[class as usize]
    }

    fn class_mut(&mut self, class: WriteClass) -> &mut ClassState {
        &mut self.classes[class as usize]
    }

    fn now(&self) -> Instant {
        #[cfg(test)]
        if let Some(now) = self.test_now {
            return now;
        }
        Instant::now()
    }
}

#[derive(Debug, Default)]
struct ClassState {
    recovery: u64,
    cleanups: usize,
    failures: u32,
    retrying: Option<u64>,
    pause: Option<Pause>,
}

#[derive(Debug)]
struct Pause {
    /// The smaller of the samples before the attempt and after cleanup.
    baseline: Option<u64>,
    retry_without_growth_at: Instant,
    retry_without_sample_at: Instant,
    at_ms: u64,
    since_ms: u64,
}

pub(in crate::data_layer) struct DiskWrite<'a> {
    checkout: Option<&'a Checkout>,
    family: &'a Family,
    gate: &'a DiskRetry,
    class: WriteClass,
    sampled: Option<u64>,
    retry: Option<u64>,
    recoveries: Option<[u64; 2]>,
    published: Option<PublishSync>,
    generation: Option<Generation>,
    adopted_state: Option<bool>,
}

impl Drop for DiskWrite<'_> {
    fn drop(&mut self) {
        let mut state = self.gate.0.lock().unwrap();
        if self.recoveries.is_some() {
            for &class in self.class.affected_by_failure() {
                state.class_mut(class).cleanups -= 1;
            }
        }
        let class = state.class_mut(self.class);
        if self.retry.is_some() && self.retry == class.retrying {
            class.retrying = None;
        }
    }
}

impl DiskWrite<'_> {
    pub(super) fn adopt_installed(&mut self) -> Result<bool, DataError> {
        if let Some(adopted) = self.adopted_state {
            return Ok(adopted);
        }
        let Some(checkout) = self.checkout else {
            return Ok(false);
        };
        let adopted = checkout.adopt_newer_publication()?;
        self.adopted_state = Some(adopted);
        Ok(adopted)
    }

    pub(in crate::data_layer) fn publish(
        &mut self,
        session: &mut WriteSession<'_>,
        change: &Publication,
    ) -> Result<Generation, DataError> {
        let outcome = session.publish(change).map_err(DataError::store)?;
        for &checkout in &change.retire_checkouts {
            super::kept_graph::remove_checkout(self.family, checkout);
        }
        self.published = Some(outcome.sync);
        self.generation = Some(outcome.generation);
        match outcome.sync {
            // Admit siblings as soon as the writer is released, even if
            // installing the new live view takes longer.
            PublishSync::Synced => {
                self.gate.record_success(self.class);
                if let Some(checkout) = self.checkout {
                    checkout.clear_disk_failure(self.class);
                }
            }
            PublishSync::DiskFull => self.fence_disk_full(),
            PublishSync::Unconfirmed => {}
        }
        Ok(outcome.generation)
    }

    /// Once the installed generation is serving, only start another write
    /// phase if the previous one did not run out of space.
    pub(in crate::data_layer) fn next_phase(&mut self) -> Result<(), DataError> {
        if self.published == Some(PublishSync::DiskFull) {
            return Err(DataError::DiskFull);
        }
        self.published = None;
        Ok(())
    }

    pub(super) fn commit_delta(
        &mut self,
        mut session: WriteSession<'_>,
        change: &Publication,
    ) -> Result<Generation, DataError> {
        #[cfg(any(test, feature = "test-support"))]
        crate::disk_full::inject_for_test(self.family.dir(), "publish")
            .map_err(DataError::store)?;
        let generation = self.publish(&mut session, change)?;
        #[cfg(test)]
        super::publication_tests::after_delta_commit();
        let _ = session.reclaim();
        Ok(generation)
    }

    fn fence_disk_full(&mut self) {
        if self.recoveries.is_some() {
            return;
        }
        let mut state = self.gate.0.lock().unwrap();
        for &affected in self.class.affected_by_failure() {
            state.class_mut(affected).cleanups += 1;
        }
        self.recoveries = Some(state.classes.each_ref().map(|class| class.recovery));
    }

    fn finish_disk_full(&mut self) {
        self.fence_disk_full();
        // A best-effort cleaning is not worth evicting a saved call graph.
        if self.checkout.is_some() {
            super::kept_graph::evict(self.family);
        }
        // The operation has dropped its handles and session. Do not wait on
        // another writer or treat a cleanup error as a retry.
        if let Ok(Some(mut writer)) = self.family.try_write() {
            writer.reclaim_dead_build_workspaces();
            let _ = writer.reclaim();
        }
        let after = crate::disk_full::volume_space(self.family.dir());
        let baseline = self
            .sampled
            .zip(after)
            .map(|(before, after)| before.min(after.available));
        let mut state = self.gate.0.lock().unwrap();
        let now = state.now();
        let recoveries = self.recoveries.expect("disk-full cleanup is fenced");
        // A newer success wins over this cleanup. A failed edit can start a
        // pause for larger writes but must not move their existing schedule.
        for &affected in self.class.affected_by_failure() {
            let class_state = state.class_mut(affected);
            if class_state.recovery == recoveries[affected as usize]
                && (affected == self.class || class_state.pause.is_none())
            {
                class_state.failed(baseline, now);
            }
        }
    }
}

impl<'a> DiskWrite<'a> {
    fn begin(
        family: &'a Family,
        gate: &'a DiskRetry,
        checkout: Option<&'a Checkout>,
        class: WriteClass,
    ) -> Result<Self, DataError> {
        let sampled = crate::disk_full::volume_space(family.dir());
        let mut state = gate.0.lock().unwrap();
        if !state.class(class).ready(sampled, state.now()) {
            return Err(DataError::DiskFullWaiting);
        }
        state.serial = state.serial.wrapping_add(1);
        let serial = state.serial;
        let class_state = state.class_mut(class);
        // A no-op survey or cancelled job can finish without writing.
        let retry = class_state.pause.as_ref().map(|_| serial);
        if retry.is_some() {
            class_state.retrying = retry;
        }
        Ok(Self {
            checkout,
            family,
            gate,
            class,
            sampled: sampled.map(|space| space.available),
            retry,
            recoveries: None,
            published: None,
            generation: None,
            adopted_state: None,
        })
    }
}

/// Upkeep has no checkout to adopt or refresh. It shares the family's write
/// pause and recovery, but checks its own snapshot under a nonblocking writer.
pub(super) fn family_write_attempt<T>(
    family: &Family,
    run: impl FnOnce(&mut DiskWrite<'_>) -> Result<T, DataError>,
) -> Result<T, DataError> {
    let gate = DiskRetry::for_store(family, None);
    let mut write = DiskWrite::begin(family, &gate, None, WriteClass::Large)?;
    let result = run(&mut write);
    if write.published == Some(PublishSync::DiskFull) || matches!(result, Err(DataError::DiskFull))
    {
        write.finish_disk_full();
        // A rename can have committed before the final sync failed. The
        // caller still has to report the publication that readers can see.
    }
    result
}

impl ClassState {
    fn ready(&self, available: Option<VolumeSpace>, now: Instant) -> bool {
        if self.cleanups != 0 {
            return false;
        }
        let Some(pause) = self.pause.as_ref() else {
            return true;
        };
        if self.retrying.is_some() {
            return false;
        }
        match pause.baseline.zip(available) {
            Some((baseline, space)) => {
                let growth = space.capacity.div_ceil(100).clamp(1, MAX_GROWTH_BYTES);
                space.available.saturating_sub(baseline) >= growth
                    || now >= pause.retry_without_growth_at
            }
            None => now >= pause.retry_without_sample_at,
        }
    }

    fn failed(&mut self, baseline: Option<u64>, now: Instant) {
        self.failures = self.failures.saturating_add(1);
        let wait = FIRST_WAIT
            .saturating_mul(1 << (self.failures - 1).min(16))
            .min(MAX_WAIT);
        let at_ms = epoch_ms(SystemTime::now());
        let since_ms = self.pause.as_ref().map_or(at_ms, |pause| pause.since_ms);
        self.pause = Some(Pause {
            baseline,
            retry_without_growth_at: now + MAX_WAIT,
            retry_without_sample_at: now + wait,
            at_ms,
            since_ms,
        });
    }
}

/// Retry timing for a large shared-cache write that has no checkout family.
#[derive(Default)]
pub(crate) struct SharedCacheDiskRetry(ClassState);

impl SharedCacheDiskRetry {
    pub(crate) fn failed(&mut self, before: Option<VolumeSpace>, after: Option<VolumeSpace>) {
        let baseline = before
            .zip(after)
            .map(|(before, after)| before.available.min(after.available));
        self.0.failed(baseline, Instant::now());
    }

    pub(crate) fn ready(&self, sample: Option<VolumeSpace>) -> bool {
        self.0.ready(sample, Instant::now())
    }
}

impl Checkout {
    #[cfg(test)]
    pub(crate) fn set_disk_retry_time_for_test(&self, now: Instant) {
        self.disk_retry.0.lock().unwrap().test_now = Some(now);
    }

    /// Scans text only so text queries can start before the call graph.
    /// Returns false when an installed text view makes the scan unnecessary.
    #[doc(hidden)]
    pub fn publish_text_first(&self) -> Result<bool, DataError> {
        let Some(reservation) = self.reserve_build() else {
            return Ok(false);
        };
        let result = self.disk_write_attempt(WriteClass::Large, |write| {
            if write.adopt_installed()? {
                return Ok(false);
            }
            self.publish_text(&mut BuildReport::default(), write)
        });
        if matches!(result, Err(DataError::DiskFull)) {
            self.note_outcome("build", &result);
        }
        drop(reservation);
        self.notify_readiness_change();
        result
    }

    /// Publishes what changed since the publication in a segment of its
    /// own: the changed contents' text and records, and the fragments of
    /// the files whose resolution or stored terms changed, with the
    /// checkout's new state naming every path's fragment. Queries then
    /// answer from that publication with nothing laid over it, and a
    /// restart starts from it. `None` when there is nothing to publish, the
    /// call graph has not resolved every change yet (refresh first), a
    /// build is running, or another process published this checkout
    /// meanwhile; the checkout then serves that publication.
    ///
    /// # Errors
    ///
    /// When stored call-graph data is damaged or the store cannot be written.
    /// A failed commit publishes nothing; an error preparing the view or
    /// report afterwards does not undo a successful commit. If the final
    /// directory sync runs out of space, the installed generation still serves.
    pub fn publish_changes(&self) -> Result<Option<DeltaReport>, DataError> {
        let result = self.disk_write_attempt(WriteClass::Small, |write| {
            self.publish_changes_as(false, write)
        });
        if !matches!(result, Ok(None)) {
            self.note_write_pause("publish", &result);
        }
        result
    }

    pub(super) fn note_write_pause<T>(&self, stage: &'static str, result: &Result<T, DataError>) {
        if matches!(result, Err(DataError::DiskFull)) {
            self.note_outcome(stage, result);
        } else if result.is_ok() {
            let own = self
                .live
                .read()
                .expect("no panics while holding it")
                .failure
                .clone();
            if self.effective_failure(own).is_some_and(|failure| {
                failure.stage == stage && family_pause_class(&failure).is_none()
            }) {
                self.note_outcome(stage, result);
            }
        }
    }

    pub(crate) fn disk_paused(&self, class: WriteClass) -> bool {
        self.disk_retry
            .0
            .lock()
            .unwrap()
            .class(class)
            .pause
            .is_some()
    }

    pub(super) fn effective_failure(&self, local: Option<Failure>) -> Option<Failure> {
        let state = self.disk_retry.0.lock().unwrap();
        let paused = [WriteClass::Large, WriteClass::Small]
            .into_iter()
            .filter_map(|class| {
                state
                    .class(class)
                    .pause
                    .as_ref()
                    .map(|pause| (class, pause.at_ms))
            })
            .max_by_key(|(_, at_ms)| *at_ms);
        match paused {
            Some((class, at_ms)) => Some(Failure {
                stage: local
                    .as_ref()
                    .filter(|failure| family_pause_class(failure) == Some(class))
                    .map_or(
                        match class {
                            WriteClass::Large => "build",
                            WriteClass::Small => "publish",
                        },
                        |failure| failure.stage,
                    ),
                error: crate::view_disk_full::MESSAGE.to_string(),
                refusal: None,
                busy: false,
                names_no_member: true,
                at_ms,
            }),
            None => local.filter(|failure| family_pause_class(failure).is_none()),
        }
    }

    /// Timer poll: the authoritative check is still at the write boundary.
    pub(crate) fn disk_retry_ready(&self, class: WriteClass) -> bool {
        let sample = if self.disk_paused(class) {
            crate::disk_full::volume_space(self.family.dir())
        } else {
            None
        };
        let state = self.disk_retry.0.lock().unwrap();
        state.class(class).ready(sample, state.now())
    }

    fn begin_disk_write(&self, class: WriteClass) -> Result<DiskWrite<'_>, DataError> {
        DiskWrite::begin(&self.family, &self.disk_retry, Some(self), class)
    }

    #[cfg(test)]
    pub(super) fn disk_write<T>(
        &self,
        run: impl FnOnce() -> Result<T, DataError>,
    ) -> Result<T, DataError> {
        self.disk_write_attempt(WriteClass::Large, |_| {
            let result = run();
            if result.is_ok() {
                self.disk_retry.record_success(WriteClass::Large);
                self.clear_disk_failure(WriteClass::Large);
            }
            result
        })
    }

    pub(in crate::data_layer) fn disk_write_attempt<T>(
        &self,
        class: WriteClass,
        run: impl FnOnce(&mut DiskWrite<'_>) -> Result<T, DataError>,
    ) -> Result<T, DataError> {
        let mut write = self.begin_disk_write(class)?;
        let result = (|| {
            if write.retry.is_some() {
                write.adopt_installed()?;
            }
            run(&mut write)
        })();
        // A successful sync lets writes resume, but opening the published
        // view can still run out of space while writing its lease.
        let full = write.published == Some(PublishSync::DiskFull)
            || matches!(result, Err(DataError::DiskFull));
        if full {
            write.finish_disk_full();
        }
        let generation = write.generation;
        drop(write);
        if let Some(generation) = generation {
            super::super::runtime::family_published(self, generation);
        }
        if full {
            Err(DataError::DiskFull)
        } else {
            result
        }
    }

    fn clear_disk_failure(&self, class: WriteClass) {
        let mut live = self.write_live();
        if live.failure.as_ref().and_then(family_pause_class) == Some(class) {
            live.failure = None;
            drop(live);
            self.touch_memory();
            self.notify_readiness_change();
        }
    }
}

fn family_pause_class(failure: &Failure) -> Option<WriteClass> {
    if !crate::view_disk_full::is_message(&failure.error) {
        return None;
    }
    match failure.stage {
        "build" | "fold" | "fold_other" => Some(WriteClass::Large),
        "publish" => Some(WriteClass::Small),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn disk_full_fallback_does_not_exceed_thirty_minutes() {
        let mut state = ClassState {
            failures: u32::MAX,
            ..ClassState::default()
        };
        let before = Instant::now();
        state.failed(None, before);
        let through = Instant::now() + Duration::from_secs(30 * 60);
        assert!(!state.ready(None, before));
        assert!(state.ready(None, through));
    }

    #[test]
    fn disk_full_growth_threshold_uses_one_percent_on_small_volumes() {
        let mut state = ClassState::default();
        let now = Instant::now();
        state.failed(Some(50_000), now);
        let sample = |available| {
            Some(VolumeSpace {
                available,
                capacity: 100_000,
            })
        };
        assert!(!state.ready(sample(50_999), now));
        assert!(state.ready(sample(51_000), now));
    }
}
