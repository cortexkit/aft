//! The whole call-graph builds running in this process, by what they build.
//!
//! Two worktrees opened together at a commit that no checkout has published
//! both find nothing close enough to start from. If both built everything,
//! the second would only repeat the first one's work. So a build notes here
//! which files it is about to resolve, and one that needs nearly the same
//! waits until the first has ended and then looks again for a state to start
//! from (see [`super::sibling`]).
//!
//! A build that waits is not noted, so two can never wait for each other. If
//! the build ahead ends without publishing, whichever waiting one gets here
//! first builds, and the others wait for that one.

use super::*;
use crate::data_layer::callgraph::resolver_pool::Waiters;
use crate::data_layer::runtime::pool;
use std::time::Duration;

struct Running {
    id: u64,
    family: PathBuf,
    contents: Arc<CheckoutState>,
    waiters: Arc<Waiters>,
}

struct List {
    running: Vec<Running>,
    next: u64,
}

static LIST: parking_lot::Mutex<List> = parking_lot::Mutex::new(List {
    running: Vec::new(),
    next: 0,
});
static ENDED: parking_lot::Condvar = parking_lot::Condvar::new();

/// Keeps a build noted until it ends, however it ends.
pub(super) struct WholeBuild(u64);

impl Drop for WholeBuild {
    fn drop(&mut self) {
        LIST.lock().running.retain(|running| running.id != self.0);
        ENDED.notify_all();
    }
}

/// A running build of nearly the same files.
pub(super) struct BuildAhead {
    id: u64,
    waiters: Arc<Waiters>,
}

/// Notes that `checkout` is about to resolve every file of `contents`, unless
/// a running build of the same repository already resolves files that differ
/// from those in at most `most` paths. `None` for `most` never waits.
pub(super) fn begin(
    checkout: &Checkout,
    contents: Arc<CheckoutState>,
    most: Option<usize>,
) -> Result<WholeBuild, BuildAhead> {
    let family = checkout.family.dir();
    let mut list = LIST.lock();
    if let Some(ahead) = most.and_then(|most| {
        list.running.iter().find(|running| {
            running.family == family
                && differing_members(&running.contents, &contents, most.saturating_add(1)) <= most
        })
    }) {
        return Err(BuildAhead {
            id: ahead.id,
            waiters: Arc::clone(&ahead.waiters),
        });
    }
    let id = list.next;
    list.next += 1;
    list.running.push(Running {
        id,
        family: family.to_path_buf(),
        contents,
        waiters: Arc::clone(&checkout.resolver_waiters),
    });
    Ok(WholeBuild(id))
}

impl BuildAhead {
    /// Waits for the build to end, for `checkout`, which holds neither a build
    /// place nor any lock meanwhile, and gives its place in the background
    /// pool to other work. A call that waits for `checkout`'s call graph
    /// counts as waiting for the build ahead, which then runs as fast as
    /// `checkout`'s own would.
    ///
    /// # Errors
    ///
    /// [`DataError::Cancelled`] when the job that waits is cancelled.
    pub(super) fn wait(&self, checkout: &Checkout) -> Result<(), DataError> {
        let started = Instant::now();
        let result = pool::without_place(checkpoint, || {
            let mut asked_for = None;
            loop {
                checkpoint()?;
                if checkout.resolver_waiters.any() {
                    asked_for.get_or_insert_with(|| self.waiters.enter());
                } else {
                    asked_for = None;
                }
                let mut list = LIST.lock();
                if !list.running.iter().any(|running| running.id == self.id) {
                    return Ok(());
                }
                #[cfg(test)]
                tests::note_waiting(checkout.root());
                // Neither a cancelled job nor a call that starts to wait
                // wakes this, so look at both now and then.
                ENDED.wait_for(&mut list, Duration::from_millis(50));
            }
        });
        crate::slog_info!(
            "call-graph build waited for another checkout's build of nearly the same files: root={} wait_ms={:.0} cancelled={}",
            checkout.root().display(),
            elapsed_ms(started),
            result.is_err()
        );
        result
    }
}

#[cfg(test)]
mod tests;
