//! When the daemon gives back index storage nobody uses, and what it keeps
//! from that: every root with an open session, and every standing root.
//!
//! The maintenance tick only decides that a pass is due and copies the open
//! roots. The pass itself runs on a worker of its own, because it reads and
//! deletes large files and belongs to no root.

use super::*;
use crate::config::Config;
use crate::config_resolve::{resolve_config, ConfigTier};
use crate::data_layer::checkout::{StorageUpkeep, UpkeepRequest};

/// Session binds and their first builds come first.
const FIRST_PASS_AFTER: Duration = Duration::from_secs(10 * 60);
const PASS_EVERY: Duration = Duration::from_secs(60 * 60);

/// The largest project config a pass reads.
const CONFIG_READ_LIMIT: usize = 1024 * 1024;

pub(super) struct IndexUpkeep {
    next_at: Instant,
    /// The roots open when the pass was requested.
    open_roots: Arc<StdMutex<Vec<ProjectRootId>>>,
    worker: standing::StandingWorker,
}

impl IndexUpkeep {
    pub(super) fn start(
        storage: &Path,
        standing: Arc<standing::StandingActor>,
        executor: Arc<Executor>,
        settings: Option<Arc<AppContext>>,
    ) -> Self {
        let open_roots = Arc::new(StdMutex::new(Vec::new()));
        let storage = storage.to_path_buf();
        let requested = Arc::clone(&open_roots);
        let mut upkeep = StorageUpkeep::default();
        let worker = standing::StandingWorker::start(move || {
            let open = std::mem::take(
                &mut *requested
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner),
            );
            let settings = settings.as_ref().map_or_else(
                || Arc::new(Config::default()),
                |context| context.config_unpinned(),
            );
            run_pass(
                &mut upkeep,
                &storage,
                &open,
                standing.standing_folders(),
                &executor,
                settings.idle.checkout_hours,
            );
        });
        Self {
            next_at: Instant::now() + FIRST_PASS_AFTER,
            open_roots,
            worker,
        }
    }

    /// Requests a pass when one is due. Runs on the frame loop, so it only
    /// copies the open roots.
    pub(super) fn request_if_due(
        &mut self,
        now: Instant,
        live_roots: &HashMap<ProjectRootId, RootMeta>,
        pending_binds: &HashMap<RouteChannel, PendingBind>,
        root_channels: &HashMap<ProjectRootId, HashSet<RouteChannel>>,
    ) {
        if now < self.next_at {
            return;
        }
        self.next_at = now + PASS_EVERY;
        *self
            .open_roots
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) =
            open_roots(live_roots, pending_binds, root_channels);
        self.worker.request();
    }
}

/// Every root a session is connected to, or connecting to now.
fn open_roots(
    live_roots: &HashMap<ProjectRootId, RootMeta>,
    pending_binds: &HashMap<RouteChannel, PendingBind>,
    root_channels: &HashMap<ProjectRootId, HashSet<RouteChannel>>,
) -> Vec<ProjectRootId> {
    let held = live_roots
        .iter()
        .filter(|(_, meta)| !meta.project_holds.is_empty())
        .map(|(root, _)| root.clone());
    let connected = root_channels
        .iter()
        .filter(|(_, channels)| !channels.is_empty())
        .map(|(root, _)| root.clone());
    roots_with_bind_in_flight(pending_binds, live_roots)
        .into_iter()
        .chain(held)
        .chain(connected)
        .collect()
}

fn run_pass(
    upkeep: &mut StorageUpkeep,
    storage: &Path,
    open: &[ProjectRootId],
    standing: Option<Vec<PathBuf>>,
    executor: &Executor,
    checkout_hours: u32,
) {
    // Which roots are standing is not known yet: the next pass will know.
    let Some(mut in_use) = standing else { return };
    for root in open {
        in_use.push(root.as_path().to_path_buf());
        // The checkout is bound at the folder the session was configured
        // with, which may be spelled another way than the root's id.
        if let Some(context) = executor.actor_context(root) {
            in_use.extend(context.canonical_cache_root_opt());
        }
    }
    upkeep.run(&UpkeepRequest {
        storage,
        in_use: &in_use,
        keep_for: hours(checkout_hours),
        project_keep_for: &|root| project_checkout_hours(root, checkout_hours).map(hours),
        now: std::time::SystemTime::now(),
    });
}

fn hours(hours: u32) -> Duration {
    Duration::from_secs(u64::from(hours) * 60 * 60)
}

/// `idle.checkout_hours` as the project at `root` has it, over the user's
/// `checkout_hours`; `None` when the project has no config file that can be
/// read.
fn project_checkout_hours(root: &Path, checkout_hours: u32) -> Option<u32> {
    let file = std::fs::File::open(crate::config_live::project_config_path(root)).ok()?;
    let project = crate::subc_config::read_bounded_config(file, CONFIG_READ_LIMIT).ok()?;
    let tier = |tier: &str, doc: String| ConfigTier {
        tier: tier.to_string(),
        source: tier.to_string(),
        doc,
    };
    let user = format!(r#"{{"idle": {{"checkout_hours": {checkout_hours}}}}}"#);
    let resolved = resolve_config(&[tier("user", user), tier("project", project)]);
    Some(resolved.config.idle.checkout_hours)
}

#[cfg(test)]
mod tests;
