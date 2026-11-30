use super::{BuildReport, Checkout, DataError, Failure};
use aft_store::{family::Family, ids::FamilyId};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime};

const FIRST_WAIT: Duration = Duration::from_secs(5);
const MAX_WAIT: Duration = Duration::from_secs(30 * 60);

#[derive(Debug, Default)]
pub(super) struct DiskRetry(Mutex<State>);

#[derive(Default)]
struct Registry {
    entries: HashMap<(PathBuf, FamilyId), Arc<DiskRetry>>,
    sweep_at: usize,
}

impl DiskRetry {
    pub(super) fn for_family(family: &Family) -> Arc<Self> {
        static REGISTRY: OnceLock<Mutex<Registry>> = OnceLock::new();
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
                .retain(|_, gate| Arc::strong_count(gate) > 1 || gate.paused().is_some());
            registry.sweep_at = registry.entries.len().saturating_mul(2).max(64);
        }
        Arc::clone(registry.entries.entry((path, family.id())).or_default())
    }

    fn paused(&self) -> Option<u64> {
        self.0
            .lock()
            .unwrap()
            .pause
            .as_ref()
            .map(|pause| pause.at_ms)
    }
}

#[derive(Debug, Default)]
struct State {
    serial: u64,
    recovery: u64,
    cleanups: usize,
    failures: u32,
    pause: Option<Pause>,
}

#[derive(Debug)]
struct Pause {
    /// The smaller of the samples before the attempt and after cleanup.
    baseline: Option<u64>,
    retrying: Option<u64>,
    retry_at: Instant,
    at_ms: u64,
}

struct Attempt<'a> {
    gate: &'a DiskRetry,
    sampled: Option<u64>,
    retry: Option<u64>,
    cleaning: bool,
}

impl Drop for Attempt<'_> {
    fn drop(&mut self) {
        let mut state = self.gate.0.lock().unwrap();
        state.cleanups -= usize::from(self.cleaning);
        if let Some(serial) = self.retry {
            if let Some(pause) = state
                .pause
                .as_mut()
                .filter(|pause| pause.retrying == Some(serial))
            {
                pause.retrying = None;
            }
        }
    }
}

impl State {
    fn ready(&self, available: Option<u64>, now: Instant) -> bool {
        if self.cleanups != 0 {
            return false;
        }
        let Some(pause) = self.pause.as_ref() else {
            return true;
        };
        if pause.retrying.is_some() {
            return false;
        }
        match pause.baseline.zip(available) {
            Some((baseline, space)) => space > baseline,
            None => now >= pause.retry_at,
        }
    }

    fn failed(&mut self, baseline: Option<u64>) {
        self.failures = self.failures.saturating_add(1);
        let wait = FIRST_WAIT
            .saturating_mul(1 << (self.failures - 1).min(16))
            .min(MAX_WAIT);
        self.pause = Some(Pause {
            baseline,
            retrying: None,
            retry_at: Instant::now() + wait,
            at_ms: SystemTime::now()
                .duration_since(SystemTime::UNIX_EPOCH)
                .map_or(0, |time| {
                    u64::try_from(time.as_millis()).unwrap_or(u64::MAX)
                }),
        });
    }
}

impl Checkout {
    /// Scans text only so text queries can start before the call graph.
    /// Returns false if another process published first and we serve its view.
    #[doc(hidden)]
    pub fn publish_text_first(&self) -> Result<bool, DataError> {
        let result = self.disk_write_if(
            || self.publish_text(&mut BuildReport::default()),
            |written| *written,
        );
        if matches!(result, Err(DataError::DiskFull)) {
            self.note_outcome("build", &result);
        }
        result
    }

    pub(super) fn note_write_pause<T>(&self, stage: &'static str, result: &Result<T, DataError>) {
        if matches!(result, Err(DataError::DiskFull)) {
            self.note_outcome(stage, result);
        } else if result.is_ok() {
            if let Some(failure) = self.last_failure().filter(|failure| {
                failure.stage == stage
                    || (stage == "publish"
                        && matches!(failure.stage, "fold" | "fold_other")
                        && crate::view_disk_full::is_message(&failure.error))
            }) {
                self.note_outcome(failure.stage, result);
            }
        }
    }

    pub(crate) fn disk_paused(&self) -> bool {
        self.disk_retry.paused().is_some()
    }

    pub(super) fn effective_failure(&self, local: Option<Failure>) -> Option<Failure> {
        match self.disk_retry.paused() {
            Some(at_ms) => Some(Failure {
                stage: local
                    .as_ref()
                    .filter(|failure| is_family_pause(failure))
                    .map_or("build", |failure| failure.stage),
                error: crate::view_disk_full::MESSAGE.to_string(),
                refusal: None,
                busy: false,
                at_ms,
            }),
            None => local.filter(|failure| !is_family_pause(failure)),
        }
    }

    /// Timer poll: the authoritative check is still at the write boundary.
    pub(crate) fn disk_retry_ready(&self) -> bool {
        if !self.disk_paused() {
            return self
                .disk_retry
                .0
                .lock()
                .unwrap()
                .ready(None, Instant::now());
        }
        let sample = crate::disk_full::available_bytes(self.family.dir());
        self.disk_retry
            .0
            .lock()
            .unwrap()
            .ready(sample, Instant::now())
    }

    fn begin_disk_write(&self) -> Result<Attempt<'_>, DataError> {
        let sampled = crate::disk_full::available_bytes(self.family.dir());
        let mut state = self.disk_retry.0.lock().unwrap();
        if !state.ready(sampled, Instant::now()) {
            return Err(DataError::DiskFullWaiting);
        }
        state.serial = state.serial.wrapping_add(1);
        let serial = state.serial;
        let retry = state.pause.as_mut().map(|pause| {
            // Do not let a second operation consume the same growth while
            // this attempt is still determining whether it can write.
            pause.retrying = Some(serial);
            serial
        });
        Ok(Attempt {
            gate: &self.disk_retry,
            sampled,
            retry,
            cleaning: false,
        })
    }

    pub(super) fn disk_write<T>(
        &self,
        run: impl FnOnce() -> Result<T, DataError>,
    ) -> Result<T, DataError> {
        self.disk_write_if(run, |_| true)
    }

    pub(in crate::data_layer) fn disk_write_if<T>(
        &self,
        run: impl FnOnce() -> Result<T, DataError>,
        wrote: impl FnOnce(&T) -> bool,
    ) -> Result<T, DataError> {
        let mut attempt = self.begin_disk_write()?;
        let result = run();
        if matches!(result, Err(DataError::DiskFull)) {
            let recovery = {
                let mut state = self.disk_retry.0.lock().unwrap();
                state.cleanups += 1;
                attempt.cleaning = true;
                state.recovery
            };
            // The failed operation has dropped its handles and session. Do
            // not wait on another writer or treat a cleanup error as a retry.
            if let Ok(Some(mut writer)) = self.family.try_write() {
                writer.reclaim_dead_build_workspaces();
                let _ = writer.reclaim();
            }
            let after = crate::disk_full::available_bytes(self.family.dir());
            let mut state = self.disk_retry.0.lock().unwrap();
            // A write that succeeded while cleanup was running is newer
            // evidence than the error that began this cleanup.
            if state.recovery == recovery {
                state.failed(
                    attempt
                        .sampled
                        .zip(after)
                        .map(|(before, after)| before.min(after)),
                );
            }
        } else if result.as_ref().is_ok_and(wrote) {
            {
                let mut state = self.disk_retry.0.lock().unwrap();
                state.pause = None;
                state.failures = 0;
                state.recovery = state.recovery.wrapping_add(1);
            }
            let mut live = self.write_live();
            if live.failure.as_ref().is_some_and(is_family_pause) {
                live.failure = None;
                drop(live);
                self.touch_memory();
                self.notify_readiness_change();
            }
        }
        result
    }
}

fn is_family_pause(failure: &Failure) -> bool {
    failure.stage != "refresh" && crate::view_disk_full::is_message(&failure.error)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn disk_full_fallback_does_not_exceed_thirty_minutes() {
        let mut state = State {
            failures: u32::MAX,
            ..State::default()
        };
        let before = Instant::now();
        state.failed(None);
        let through = Instant::now() + Duration::from_secs(30 * 60);
        assert!(!state.ready(None, before));
        assert!(state.ready(None, through));
    }
}
