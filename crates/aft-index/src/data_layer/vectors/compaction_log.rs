use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use crate::clock::ThreadCpuSample;

use super::MergeReport;

const INTERVAL: Duration = Duration::from_secs(600);

#[derive(Clone, Copy)]
pub(super) enum Outcome {
    NotReady,
    FillLockBusy,
    PrecheckRejected,
    InsufficientAgeOrCount,
    TierRejected,
    BudgetRejected,
    Committed,
    Failed,
}

#[derive(Clone, Copy)]
pub(super) enum Phase {
    WriterOpenValidation,
    ReachabilitySelection,
    CopyPublish,
}

pub(super) struct Check<'a> {
    family: &'a Path,
    outcome: Outcome,
    victim_bytes: u64,
    output_bytes: u64,
    cpu: [Option<Duration>; 3],
    active: Option<(Phase, Option<ThreadCpuSample>)>,
}

impl<'a> Check<'a> {
    pub(super) fn new(family: &'a Path) -> Self {
        Self {
            family,
            outcome: Outcome::Failed,
            victim_bytes: 0,
            output_bytes: 0,
            cpu: [None; 3],
            active: None,
        }
    }

    pub(super) fn outcome(&mut self, outcome: Outcome) {
        self.outcome = outcome;
    }

    pub(super) fn committed(&mut self, report: &MergeReport) {
        self.outcome(Outcome::Committed);
        self.victim_bytes = report.merged_bytes;
        self.output_bytes = report.segment_bytes;
    }

    pub(super) fn phase(&mut self, next: Phase) {
        let now = ThreadCpuSample::now();
        self.end_phase(now);
        self.active = Some((next, now));
    }

    pub(super) fn finish_phase(&mut self) {
        if self.active.is_some() {
            self.end_phase(ThreadCpuSample::now());
        }
    }

    fn end_phase(&mut self, now: Option<ThreadCpuSample>) {
        if let Some((phase, start)) = self.active.take() {
            self.cpu[phase as usize] = ThreadCpuSample::elapsed(start, now);
        }
    }
}

impl Drop for Check<'_> {
    fn drop(&mut self) {
        self.finish_phase();
        static ROLLUPS: OnceLock<Mutex<Rollups>> = OnceLock::new();
        let due = ROLLUPS
            .get_or_init(Mutex::default)
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .record(self, Instant::now());
        for (family, totals) in due {
            totals.log(&family);
        }
    }
}

#[derive(Default)]
struct Rollups {
    windows: HashMap<PathBuf, (Instant, Totals)>,
    last_sweep: Option<Instant>,
}

impl Rollups {
    fn record(&mut self, check: &Check<'_>, now: Instant) -> Vec<(PathBuf, Totals)> {
        if let Some((_, totals)) = self.windows.get_mut(check.family) {
            totals.add(check);
        } else {
            let mut totals = Totals::default();
            totals.add(check);
            self.windows.insert(check.family.to_owned(), (now, totals));
        }

        // A check also flushes expired windows of inactive families once per
        // interval so they do not have to run another merge to be reported.
        if self.last_sweep.is_none_or(|last| now - last >= INTERVAL) {
            self.last_sweep = Some(now);
            return self
                .windows
                .extract_if(|_, (started, _)| now - *started >= INTERVAL)
                .map(|(family, (_, totals))| (family, totals))
                .collect();
        }
        if self
            .windows
            .get(check.family)
            .is_some_and(|(started, _)| now - *started >= INTERVAL)
        {
            if let Some((family, (_, totals))) = self.windows.remove_entry(check.family) {
                return vec![(family, totals)];
            }
        }
        Vec::new()
    }
}

#[derive(Default)]
struct Totals {
    counts: [u64; 8],
    victim_bytes: u64,
    output_bytes: u64,
    cpu: [Option<Duration>; 3],
}

impl Totals {
    fn add(&mut self, check: &Check<'_>) {
        self.counts[check.outcome as usize] += 1;
        self.victim_bytes += check.victim_bytes;
        self.output_bytes += check.output_bytes;
        for (total, sample) in self.cpu.iter_mut().zip(check.cpu) {
            if let Some(sample) = sample {
                *total = Some(total.unwrap_or_default().saturating_add(sample));
            }
        }
    }

    fn log(self, family: &Path) {
        let [not_ready, fill_lock_busy, precheck_rejected, insufficient_age_or_count, tier_rejected, budget_rejected, committed, failed] =
            self.counts;
        let [writer_open_validation_cpu_us, reachability_selection_cpu_us, copy_publish_cpu_us] =
            self.cpu.map(|sample| sample.map(|cpu| cpu.as_micros()));
        crate::slog_info!(
            "data layer vector compaction rollup: family={} not_ready={not_ready} fill_lock_busy={fill_lock_busy} precheck_rejected={precheck_rejected} insufficient_age_or_count={insufficient_age_or_count} tier_rejected={tier_rejected} budget_rejected={budget_rejected} committed={committed} failed={failed} victim_bytes={} output_bytes={} writer_open_validation_cpu_us={writer_open_validation_cpu_us:?} reachability_selection_cpu_us={reachability_selection_cpu_us:?} copy_publish_cpu_us={copy_publish_cpu_us:?}",
            family.display(),
            self.victim_bytes,
            self.output_bytes,
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rollups_count_outcomes_and_bytes_by_family_without_emitting_early() {
        use std::mem::ManuallyDrop;

        let start = Instant::now();
        let mut rollups = Rollups::default();
        let mut first = ManuallyDrop::new(Check::new(Path::new("first")));
        let mut second = ManuallyDrop::new(Check::new(Path::new("second")));
        first.outcome(Outcome::PrecheckRejected);
        second.outcome(Outcome::NotReady);
        assert!(rollups.record(&first, start).is_empty());
        assert!(rollups.record(&second, start).is_empty());

        first.committed(&MergeReport {
            merged_bytes: 81,
            segment_bytes: 59,
            ..MergeReport::default()
        });
        first.cpu[Phase::WriterOpenValidation as usize] = Some(Duration::from_micros(20));
        assert!(rollups.record(&first, start + INTERVAL / 2).is_empty());
        let due = rollups.record(&first, start + INTERVAL);
        assert_eq!(due.len(), 2);
        let (_, merged) = due.iter().find(|(path, _)| path == first.family).unwrap();
        assert_eq!(merged.counts[Outcome::PrecheckRejected as usize], 1);
        assert_eq!(merged.counts[Outcome::Committed as usize], 2);
        assert_eq!((merged.victim_bytes, merged.output_bytes), (162, 118));
        assert_eq!(merged.cpu, [Some(Duration::from_micros(40)), None, None]);
        let (_, idle) = due.iter().find(|(path, _)| path == second.family).unwrap();
        assert_eq!(idle.counts[Outcome::NotReady as usize], 1);
        assert_eq!(idle.counts.iter().sum::<u64>(), 1);
        assert_eq!(idle.cpu, [None; 3]);
        assert!(rollups.record(&second, start + INTERVAL).is_empty());
        assert!(rollups
            .record(&second, start + INTERVAL * 2 - Duration::from_secs(1))
            .is_empty());
    }
}
