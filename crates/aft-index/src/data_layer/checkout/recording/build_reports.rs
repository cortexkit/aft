use super::*;
use aft_store::heap::HeapBytes as _;

/// Bound the names retained by a build regardless of how long it runs.
pub(in crate::data_layer::checkout) const BUILD_REPORT_LIMIT: usize = 4096;
const MAX_WHOLE_COMPARISONS: usize = 2;

pub(in crate::data_layer::checkout) enum BuildReports {
    Paths(BTreeSet<Vec<u8>>),
    Whole,
}

impl Default for BuildReports {
    fn default() -> Self {
        Self::Paths(BTreeSet::new())
    }
}

impl BuildReports {
    pub(in crate::data_layer::checkout) fn heap_bytes(
        &self,
        seen: &mut aft_store::heap::Seen,
    ) -> usize {
        match self {
            Self::Paths(paths) => paths.heap_bytes(seen),
            Self::Whole => 0,
        }
    }
}

/// Clears reports if a scan gives up without installing its publication.
pub(in crate::data_layer::checkout) struct TrackBuildReports<'a>(&'a Checkout);

impl Drop for TrackBuildReports<'_> {
    fn drop(&mut self) {
        self.0.write_live().build_reports = None;
    }
}

/// The overlay at the start of a whole comparison. Recording can keep
/// serving the previous publication during that scan; its new reports are
/// replayed against the result, not copied from the old publication.
struct ReplayBase {
    changes: BTreeMap<Vec<u8>, Change>,
    text: Arc<TextOverlay>,
}

impl Checkout {
    pub(in crate::data_layer::checkout) fn track_build_reports(
        &self,
    ) -> (TrackBuildReports<'_>, u64) {
        let mut live = self.write_live();
        live.build_reports = Some(BuildReports::default());
        (TrackBuildReports(self), live.sequence)
    }

    /// Called under the recording lock, including for reports that compare
    /// equal to the served view or arrive before there is a view.
    pub(super) fn note_build_paths(&self, paths: &[Vec<u8>]) {
        let mut live = self.write_live();
        let Some(BuildReports::Paths(reports)) = &mut live.build_reports else {
            return;
        };
        for path in paths {
            if matches!(self.ignore_scope(path), IgnoreScope::Whole)
                || reports.len() == BUILD_REPORT_LIMIT && !reports.contains(path)
            {
                live.build_reports = Some(BuildReports::Whole);
                break;
            }
            reports.insert(path.clone());
        }
        self.touch_memory();
    }

    /// A loss marker or an external ignore change has no bounded list of
    /// paths to replay against an overlapping build's disk scan.
    pub(in crate::data_layer) fn note_unscoped_build_change(&self) {
        let _recording = self.recording.lock().expect("no panics while holding it");
        let mut live = self.write_live();
        if live.build_reports.is_some() {
            live.build_reports = Some(BuildReports::Whole);
            self.touch_memory();
        }
    }

    pub(in crate::data_layer) fn set_build_comparison(&self, run: Arc<dyn Fn() + Send + Sync>) {
        *self.build_comparison.lock().unwrap() = Some(run);
    }

    /// Makes the scan and its replay visible in one swap. If the names no
    /// longer fit, compare every file. Recording remains open during whole
    /// scans, so next compare what arrived meanwhile. Continuous changes
    /// cannot hold publication indefinitely; readers then see a pending gap.
    pub(in crate::data_layer::checkout) fn serve_scanned(
        &self,
        snapshot: Snapshot,
        covered: u64,
    ) -> Result<(), DataError> {
        self.forget_other_version();
        let published = Arc::new(
            self.open_published(snapshot)?
                .ok_or_else(|| DataError::Store("the published state is missing".to_string()))?,
        );
        let record = || self.recording.lock().expect("no panics while holding it");
        let reports = || {
            self.write_live()
                .build_reports
                .as_mut()
                .map(std::mem::take)
                .unwrap_or_default()
        };
        let mut recording = record();
        let mut pending = reports();
        let mut comparison = None;
        while matches!(pending, BuildReports::Whole) && self.admit_build_comparison() {
            let base = self.replay_base(covered);
            let state = with_changes(&published.state, &base.changes);
            drop(recording);
            let scanned = self.prepare_replay(&state, None);
            recording = record();
            let Ok(scanned) = scanned else { break };
            comparison = Some((base, scanned));
            pending = reports();
        }

        let mut missed = matches!(pending, BuildReports::Whole);
        let mut replay = None;
        if let BuildReports::Paths(paths) = pending {
            if !paths.is_empty() {
                let paths = paths.into_iter().collect::<Vec<_>>();
                let current;
                let base = if let Some((_, scanned)) = &comparison {
                    &scanned.state
                } else {
                    current = with_changes(&published.state, &self.replay_base(covered).changes);
                    &current
                };
                replay = self
                    .recording_scopes(&paths)
                    .and_then(|scopes| self.prepare_replay(base, Some(&scopes)).ok());
                missed = replay.is_none();
            }
        }

        {
            let mut live = self.write_live();
            live.build_reports = None;
            if let Some((base, scanned)) = comparison {
                live.changes = base.changes;
                live.text = base.text;
                live.install_publication(&published, covered);
                scanned.install(&mut live);
            } else {
                live.install_publication(&published, covered);
            }
            if let Some(replay) = replay {
                replay.install(&mut live);
            }
            live.comparison.uncompared |= missed;
        }
        drop(recording);
        self.touch_memory();
        if missed {
            let compare = self.build_comparison.lock().unwrap().clone();
            if let Some(compare) = compare {
                compare();
            }
        }
        self.notify_readiness_change();
        if let Some(fill) = self.document_fill.lock().unwrap().clone() {
            fill();
        }
        Ok(())
    }

    fn replay_base(&self, covered: u64) -> ReplayBase {
        let live = self.live.read().expect("no panics while holding it");
        ReplayBase {
            changes: live
                .changes
                .iter()
                .filter(|(_, change)| change.sequence > covered)
                .map(|(path, change)| (path.clone(), change.clone()))
                .collect(),
            text: Arc::clone(&live.text),
        }
    }

    fn admit_build_comparison(&self) -> bool {
        let mut live = self.write_live();
        if live.build_comparisons >= MAX_WHOLE_COMPARISONS {
            return false;
        }
        live.build_comparisons += 1;
        true
    }

    fn prepare_replay(
        &self,
        base: &CheckoutState,
        scopes: Option<&[Vec<u8>]>,
    ) -> Result<PreparedScan, DataError> {
        let (state, changed, updated, read) =
            self.scan_recording(base, scopes, &self.layer.policy)?;
        let keep = self.keeps_recorded_sources();
        Ok(PreparedScan::new(
            base,
            state,
            &changed,
            updated.as_deref(),
            read,
            |_| keep,
        ))
    }
}
