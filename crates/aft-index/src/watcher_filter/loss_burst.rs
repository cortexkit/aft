//! One recovery for a burst of file events that lost some of them.
//!
//! A copied folder reports more events than the queues hold, and loses some
//! again and again while the rest is still being read. A recovery compares the
//! whole checkout with the disk, so the events after a loss need no work of
//! their own: the filter waits until the burst has ended and asks for one
//! recovery, which finds everything.

use super::*;

/// How long no file event may arrive before the burst counts as ended.
const BURST_QUIET: Duration = Duration::from_secs(1);
/// Events that never pause still get their recovery this long after the first
/// loss.
const BURST_AT_MOST: Duration = Duration::from_secs(10);

/// A burst that lost events and whose recovery has not been asked for yet.
struct Burst {
    reason: RescanReason,
    first_loss: Instant,
    last_event: Instant,
}

pub(super) struct LossBurst {
    open: Option<Burst>,
    pub(super) quiet: Duration,
    pub(super) at_most: Duration,
}

impl Default for LossBurst {
    fn default() -> Self {
        Self {
            open: None,
            quiet: BURST_QUIET,
            at_most: BURST_AT_MOST,
        }
    }
}

impl LossBurst {
    pub(super) fn is_open(&self) -> bool {
        self.open.is_some()
    }

    /// When the recovery is asked for, unless more events arrive.
    pub(super) fn ends_at(&self) -> Option<Instant> {
        self.open
            .as_ref()
            .map(|burst| (burst.last_event + self.quiet).min(burst.first_loss + self.at_most))
    }
}

impl WatcherFilterThread {
    /// Events were lost. Queries count as incomplete from here on, until the
    /// recovery has compared the files.
    pub(super) fn note_loss(&mut self, reason: RescanReason) {
        let now = Instant::now();
        if let Some(burst) = self.loss_burst.open.as_mut() {
            burst.last_event = now;
        } else {
            // Before the paths taken in so far are dropped, so that no query
            // finds nothing pending in between.
            self.config.counters.begin_loss_burst();
            self.loss_burst.open = Some(Burst {
                reason,
                first_loss: now,
                last_event: now,
            });
            self.config
                .counters
                .set_observed_exclusion_prefixes(self.observed_exclusion_prefixes());
        }
        self.count_loss(reason, |counters, prefixes| {
            counters.note_loss_in_burst(reason, prefixes)
        });
        self.finish_intake_batch("overflow", None);
        self.intake.forget_window();
        self.raw_paths.clear();
        self.content_only_paths.clear();
        self.removed_paths.clear();
        self.flush_deadline = None;
        self.request_config_reload();
    }

    /// Takes in an event of a burst that lost others already. Only what the
    /// recovery does not find is noted.
    pub(super) fn note_event_in_loss_burst(&mut self, event: &notify::Event) {
        let Some(burst) = self.loss_burst.open.as_mut() else {
            return;
        };
        if event.paths.is_empty() {
            return; // It named a marker only, which is no change.
        }
        burst.last_event = Instant::now();
        let counters = &self.config.counters;
        // Nobody is told of this change, so a reader that compares files on its
        // own must not count on having heard of it.
        counters.note_reporting_break();
        if watcher_event_invalidates(&event.kind) {
            counters.note_invalidating_event();
        }
        if let Some(journal) = counters.bash_changes().get() {
            // The files of a new folder are not looked up here, so a command
            // that runs now may miss some of them.
            if event.info() == Some(DIRECTORY_ARRIVAL_INFO) {
                journal.gap();
            } else {
                journal.event_for_root(event, &self.config.project_root, &self.matcher);
            }
        }
        self.config.note_config_file_events(&event.paths);
        self.record_recent_paths(&event.paths);
    }

    /// Asks for the recovery once the burst has ended. Returns false when the
    /// thread should stop.
    pub(super) fn finish_ended_loss_burst(&mut self) -> bool {
        if self
            .loss_burst
            .ends_at()
            .is_none_or(|end| Instant::now() < end)
        {
            return true;
        }
        self.finish_loss_burst()
    }

    /// Asks for the recovery of an open burst now.
    pub(super) fn finish_loss_burst(&mut self) -> bool {
        let Some(burst) = self.loss_burst.open.take() else {
            return true;
        };
        self.config
            .counters
            .set_observed_exclusion_prefixes(self.observed_exclusion_prefixes());
        self.request_config_reload();
        // The request is in the channel, or held for it, before the burst
        // stops counting as pending.
        let asked = self.send_dispatch(WatcherDispatchEvent::RescanRequired(burst.reason))
            != Dispatch::Closed;
        self.config.counters.clear_unflushed_paths();
        self.config.counters.end_loss_burst(asked);
        asked
    }

    /// Lost events may include an edited config file; the reload compares
    /// contents, so asking is cheap.
    fn request_config_reload(&self) {
        if let Some(signal) = self.config.config_reload.as_ref() {
            signal.request();
        }
    }

    /// Ends an open burst without a recovery, because the thread stops.
    pub(super) fn drop_loss_burst(&mut self) {
        if self.loss_burst.open.take().is_some() {
            self.config.counters.end_loss_burst(false);
        }
    }
}
