use super::{Checkout, DataError};
use std::sync::Mutex;

#[derive(Debug, Default)]
pub(super) struct DiskRetry(Mutex<State>);

#[derive(Debug, Default)]
struct State {
    serial: u64,
    pause: Option<Pause>,
}

#[derive(Debug)]
struct Pause {
    /// Free space before the failed attempt, not after its cleanup.
    baseline: Option<u64>,
    retrying: Option<u64>,
}

struct Attempt {
    sampled: Option<u64>,
    retry: Option<u64>,
}

impl State {
    fn ready(&mut self, available: Option<u64>) -> bool {
        let Some(pause) = self.pause.as_mut() else {
            return true;
        };
        if pause.retrying.is_some() {
            return false;
        }
        let Some(baseline) = pause.baseline else {
            // An unreadable starting measurement cannot prove growth. Use
            // the first readable sample as the baseline, not as permission.
            pause.baseline = available;
            return false;
        };
        available.is_some_and(|space| space > baseline)
    }
}

impl Checkout {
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

    /// Timer poll: the authoritative check is still at the write boundary.
    pub(crate) fn disk_retry_ready(&self) -> bool {
        let mut state = self.disk_retry.0.lock().unwrap();
        state.pause.is_none() || state.ready(crate::disk_full::available_bytes(self.family.dir()))
    }

    fn begin_disk_write(&self) -> Result<Attempt, DataError> {
        let mut state = self.disk_retry.0.lock().unwrap();
        let sampled = crate::disk_full::available_bytes(self.family.dir());
        if !state.ready(sampled) {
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
        Ok(Attempt { sampled, retry })
    }

    pub(super) fn disk_write<T>(
        &self,
        run: impl FnOnce() -> Result<T, DataError>,
    ) -> Result<T, DataError> {
        let attempt = self.begin_disk_write()?;
        let result = run();
        let full = matches!(result, Err(DataError::DiskFull));
        {
            let mut state = self.disk_retry.0.lock().unwrap();
            if full {
                // Two operations can have been admitted before either failed.
                // The later error must not lower the watermark of the first.
                let prior = state.pause.as_ref().and_then(|pause| pause.baseline);
                state.pause = Some(Pause {
                    baseline: prior.max(attempt.sampled),
                    retrying: None,
                });
            } else if let Some(retry) = attempt.retry {
                if let Some(pause) = state
                    .pause
                    .as_mut()
                    .filter(|pause| pause.retrying == Some(retry))
                {
                    if result.is_ok() {
                        state.pause = None;
                    } else {
                        pause.retrying = None;
                    }
                }
            }
        }
        if full {
            // The failed operation has dropped its handles and session. Do
            // not wait on another writer or treat a cleanup error as a retry.
            if let Ok(Some(mut writer)) = self.family.try_write() {
                writer.reclaim_dead_build_workspaces();
                let _ = writer.reclaim();
            }
        }
        result
    }
}
