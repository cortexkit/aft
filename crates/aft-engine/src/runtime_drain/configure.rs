//! Configure-owned operations registered above the runtime, with runtime-owned
//! continuation state so idle draining does not depend on command handlers.

use std::collections::VecDeque;
use std::path::Path;
use std::sync::{Arc, Once, OnceLock};
use std::time::Instant;

use crate::context::{AppContext, ConfigureMaintenanceJob};

pub(crate) type DatabaseRuntime = fn(&AppContext, &Path, &Path, crate::db::OpenMode, u64);
pub(crate) type DatabaseOpen = fn(
    &AppContext,
    &Path,
    &Path,
    crate::db::OpenMode,
    u64,
) -> crate::database_open::DatabaseOpenReport;
pub(crate) type IdentityRetry =
    fn(&crate::protocol::RawRequest, &AppContext) -> crate::protocol::Response;
pub(crate) type CacheRetry = fn(
    &crate::protocol::RawRequest,
    u64,
    &AppContext,
    &crate::config::Config,
) -> crate::protocol::Response;

#[doc(hidden)]
pub struct Hooks {
    pub drain: fn(&AppContext),
    pub drain_yielding: fn(&AppContext) -> bool,
    pub pending: fn(&AppContext, &mut ConfigureMaintenanceState) -> bool,
    pub prefix: fn(&AppContext, &mut ConfigureMaintenanceState) -> bool,
    pub unit: fn(&Arc<AppContext>, &mut ConfigureMaintenanceState) -> bool,
    pub database_runtime: DatabaseRuntime,
    pub database_open: Option<DatabaseOpen>,
    pub identity_retry: Option<IdentityRetry>,
    pub cache_retry: Option<CacheRetry>,
}

static HOOKS: OnceLock<Hooks> = OnceLock::new();
// Runtime-only embedders may never load command handlers. Without a configure
// producer there is no command-owned maintenance to drain.
static IDLE_HOOKS: Hooks = Hooks {
    drain: |_| {},
    drain_yielding: |_| false,
    pending: |_, _| false,
    prefix: |_, _| false,
    unit: |_, _| false,
    database_runtime: |_, _, _, _, _| {},
    database_open: None,
    identity_retry: None,
    cache_retry: None,
};

#[doc(hidden)]
pub fn register(hooks: Hooks) {
    let _ = HOOKS.set(hooks);
}

pub(crate) fn hooks() -> &'static Hooks {
    HOOKS.get().unwrap_or(&IDLE_HOOKS)
}

pub(crate) const MISSING_CONFIGURE_REGISTRATION: &str =
    "Operation requires commands::configure::register_runtime_hooks; no open or retry was started";

pub(crate) fn command_hooks() -> Option<&'static Hooks> {
    let hooks = HOOKS.get().filter(|hooks| {
        hooks.database_open.is_some()
            && hooks.identity_retry.is_some()
            && hooks.cache_retry.is_some()
    });
    if hooks.is_none() {
        static MISSING_REGISTRATION: Once = Once::new();
        MISSING_REGISTRATION.call_once(|| log::error!("{MISSING_CONFIGURE_REGISTRATION}"));
    }
    hooks
}

pub(crate) fn database_runtime() -> Option<DatabaseRuntime> {
    let hooks = HOOKS.get();
    if hooks.is_none() {
        static MISSING_REGISTRATION: Once = Once::new();
        MISSING_REGISTRATION.call_once(|| {
            log::error!(
                "Database retry requires commands::configure::register_runtime_hooks; no retry was started"
            );
        });
    }
    hooks.map(|hooks| hooks.database_runtime)
}

#[cfg(any(test, feature = "test-support"))]
pub(crate) fn registered() -> bool {
    HOOKS.get().is_some()
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[doc(hidden)]
pub enum ConfigureMaintenanceStage {
    #[default]
    Admission,
    DatabaseRuntime,
    SessionReplay,
    BashRuntime,
    ProjectRuntime,
    Watcher,
    ProcessFlags,
    Status,
}

impl ConfigureMaintenanceStage {
    #[doc(hidden)]
    pub fn label(self) -> &'static str {
        match self {
            Self::Admission => "admission",
            Self::DatabaseRuntime => "database_runtime",
            Self::SessionReplay => "session_replay",
            Self::BashRuntime => "bash_runtime",
            Self::ProjectRuntime => "project_runtime",
            Self::Watcher => "watcher",
            Self::ProcessFlags => "process_flags",
            Self::Status => "status",
        }
    }

    /// Initial work that runs before the first request after configure: bash
    /// replay restores the DB tasks and one bounded disk batch, so an immediate
    /// `bash_drain_completions` sees those results. Disk-only tasks beyond that
    /// batch arrive through later maintenance and completion delivery rather
    /// than delaying requests for a full disk scan. The prefix also prepares the
    /// project runtime (a queued `outline`/`glob` must see the rebuilt gitignore
    /// matcher), and the watcher start. The watcher only observes changes made
    /// after it subscribes, so a file written between the configure ack and the
    /// first request is lost for good if the start waits for a later yield: on a
    /// small tree the index is ready after one request, an ignore-rule change
    /// written right after it was never seen, and the ignored file stayed in
    /// grep results. Everything after these is housekeeping and yields to
    /// requests.
    #[doc(hidden)]
    pub fn is_non_yielding_prefix(self) -> bool {
        matches!(
            self,
            Self::Admission
                | Self::DatabaseRuntime
                | Self::SessionReplay
                | Self::BashRuntime
                | Self::ProjectRuntime
                | Self::Watcher
        )
    }
}

#[derive(Debug)]
#[doc(hidden)]
pub struct ConfigureMaintenanceContinuation {
    pub job: ConfigureMaintenanceJob,
    pub stage: ConfigureMaintenanceStage,
    pub replay_retry_at: Option<Instant>,
    pub(crate) lexical_bind_retry_at: Option<Instant>,
    pub(crate) callgraph_upgrade_retry_at: Option<Instant>,
    pub replay_error_logged: bool,
}

impl ConfigureMaintenanceContinuation {
    fn new(job: ConfigureMaintenanceJob) -> Self {
        Self {
            job,
            stage: ConfigureMaintenanceStage::Admission,
            replay_retry_at: None,
            lexical_bind_retry_at: None,
            callgraph_upgrade_retry_at: None,
            replay_error_logged: false,
        }
    }

    #[doc(hidden)]
    pub fn retry_at(&self) -> Option<Instant> {
        self.callgraph_upgrade_retry_at
            .or(self.lexical_bind_retry_at)
            .or(self.replay_retry_at)
    }
}

#[derive(Debug, Default)]
#[doc(hidden)]
pub struct ConfigureMaintenanceState {
    pub jobs: VecDeque<ConfigureMaintenanceContinuation>,
    // Freeze retry eligibility across one full drain so a deferred unit cannot
    // become due again while other units run and monopolize the same drain.
    pub replay_retry_cutoff: Option<Instant>,
    /// The root's data layer was told of the bind although the scan of saved
    /// background commands still runs. Only a newly queued job tells it again.
    pub root_bound_before_scan_ended: bool,
}

impl ConfigureMaintenanceState {
    pub(crate) fn jobs_is_empty(&self) -> bool {
        self.jobs.is_empty()
    }

    #[doc(hidden)]
    pub fn has_ready_job(&self) -> bool {
        let now = self.replay_retry_cutoff.unwrap_or_else(Instant::now);
        self.jobs.iter().any(|continuation| {
            continuation
                .retry_at()
                .is_none_or(|deadline| deadline <= now)
        })
    }

    #[doc(hidden)]
    pub fn select_ready_job(&mut self, ctx: &AppContext) -> bool {
        let now = self.replay_retry_cutoff.unwrap_or_else(Instant::now);
        let Some(index) = self.jobs.iter().position(|continuation| {
            ctx.subc_unbound_quiesced()
                || continuation
                    .retry_at()
                    .is_none_or(|deadline| deadline <= now)
        }) else {
            return false;
        };
        self.jobs.rotate_left(index);
        true
    }

    #[doc(hidden)]
    pub fn absorb_enqueued(&mut self, ctx: &AppContext) {
        let known = self.jobs.len();
        self.jobs.extend(
            ctx.drain_configure_maintenance()
                .into_iter()
                .map(ConfigureMaintenanceContinuation::new),
        );
        if self.jobs.len() > known {
            self.root_bound_before_scan_ended = false;
        }
    }

    /// True when all that is left is the scan of the folders of saved
    /// background commands: every bound session's own replay has run.
    #[doc(hidden)]
    pub fn only_scan_left(&self) -> bool {
        !self.jobs.is_empty()
            && self
                .jobs
                .iter()
                .all(|continuation| continuation.stage == ConfigureMaintenanceStage::Status)
    }

    /// Order the jobs that only continue the folder scan behind the others. A
    /// session that binds while a scan runs gets its own commands restored
    /// first, however many batches that scan still needs.
    #[doc(hidden)]
    pub fn put_scans_last(&mut self) {
        let (scans, others): (VecDeque<_>, VecDeque<_>) = std::mem::take(&mut self.jobs)
            .into_iter()
            .partition(|continuation| continuation.stage == ConfigureMaintenanceStage::Status);
        self.jobs = others;
        self.jobs.extend(scans);
    }

    /// True when the next unit to run starts a job or continues one past its
    /// request-critical prefix, so stopping here leaves no prefix half done.
    ///
    /// Why the remaining stops are safe: stopping before a job's Admission
    /// leaves the root exactly as it is after acknowledging a configure request
    /// but before submitting its deferred maintenance. Every bind already
    /// passes through that state. Past the
    /// prefix, the standalone loop already lets requests (configures and edits
    /// included) run between units. A writer that runs meanwhile either keeps
    /// the configure generation (an equivalent rebind, an LSP-path update or
    /// an edit, none of which touch what the remaining stages read) or
    /// advances it, in which case `drop_superseded_parked_continuations`
    /// discards the rest and the newer configure's own tail repeats every
    /// root-scoped stage.
    #[doc(hidden)]
    pub fn can_step_aside(&self) -> bool {
        self.jobs.front().is_none_or(|continuation| {
            continuation.stage == ConfigureMaintenanceStage::Admission
                || !continuation.stage.is_non_yielding_prefix()
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_registration_has_no_configure_work_to_drain() {
        let ctx = Arc::new(AppContext::new(
            Box::new(crate::parser::TreeSitterProvider::new()),
            crate::config::Config::default(),
        ));
        let mut state = ConfigureMaintenanceState::default();
        (IDLE_HOOKS.drain)(&ctx);
        assert!(!(IDLE_HOOKS.drain_yielding)(&ctx));
        assert!(!(IDLE_HOOKS.pending)(&ctx, &mut state));
        assert!(!(IDLE_HOOKS.prefix)(&ctx, &mut state));
        assert!(!(IDLE_HOOKS.unit)(&ctx, &mut state));
        assert!(state.jobs_is_empty());
    }
}
