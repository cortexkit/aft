//! One synchronous bind, including the standalone data checkout opened before
//! the ACK. The configure callback and the checkout use different interfaces;
//! neither may start a fresh clock. Outside a bind there is no ambient policy.

use super::{repository_identity_stamp, ArtifactCacheKeyTimings, RootCommitResolution};
use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

// Leave room for the rest of configure and a short tool request. A cold
// history walk can take over a minute, but only off the dispatch thread.
const FOREGROUND: Duration = Duration::from_secs(2);
const BACKGROUND: Duration = Duration::from_secs(90);

pub const TIMED_OUT: &str = "identity provisional: git_identity_unavailable: Git timed out; retrying in the background before starting indexes and views";
pub const EXHAUSTED: &str = "identity provisional: git_identity_unavailable: Git did not finish in time; reopen this folder to retry indexing";
pub const RETAINED: &str =
    "Git timed out; using the saved identity while AFT retries in the background";
pub const RETAINED_EXHAUSTED: &str =
    "Git timed out; using the saved identity. Reopen this folder to retry Git";

pub fn retry_pending(reasons: &[String]) -> bool {
    reasons
        .iter()
        .any(|reason| matches!(reason.as_str(), TIMED_OUT | RETAINED))
}

/// A memo can predate a topology timeout, or come from a replay refused
/// after key resolution. Neither can certify a recovery or an explicit reopen.
pub fn can_reuse_key(reasons: &[String]) -> bool {
    !replaying()
        && !reasons.iter().any(|reason| {
            matches!(
                reason.as_str(),
                TIMED_OUT | EXHAUSTED | RETAINED | RETAINED_EXHAUSTED
            )
        })
}

#[derive(Default)]
struct Bind {
    // A worker is collecting evidence for a later bind. Nobody waits for it,
    // so its history walks may queue behind other workers.
    background: bool,
    deadline: Option<Instant>,
    prepared: Option<Arc<PreparedGit>>,
    family: Option<(PathBuf, String)>,
}

thread_local! {
    static BIND: RefCell<Option<Bind>> = const { RefCell::new(None) };
}

fn scoped<T>(bind: Bind, run: impl FnOnce() -> T) -> T {
    struct Restore(Option<Bind>);
    impl Drop for Restore {
        fn drop(&mut self) {
            BIND.set(self.0.take());
        }
    }
    let _restore = Restore(BIND.replace(Some(bind)));
    run()
}

/// Reuse the enclosing dispatch or replay scope when there is one.
pub fn foreground<T>(run: impl FnOnce() -> T) -> T {
    if BIND.with_borrow(Option::is_some) {
        run()
    } else {
        scoped(Bind::default(), run)
    }
}

#[cfg(any(test, feature = "test-support"))]
pub fn expired_for_test<T>(run: impl FnOnce() -> T) -> T {
    scoped(
        Bind {
            deadline: Some(Instant::now()),
            ..Default::default()
        },
        run,
    )
}

#[cfg(any(test, feature = "test-support"))]
pub(super) fn background_for_test<T>(run: impl FnOnce() -> T) -> T {
    scoped(
        Bind {
            background: true,
            deadline: Some(Instant::now() + BACKGROUND),
            ..Default::default()
        },
        run,
    )
}

/// Occupy every history walk slot, like slow workers on other projects.
#[cfg(any(test, feature = "test-support"))]
pub fn hold_history_walks_for_test() -> impl Sized {
    use super::history_walk::slot_for_test;
    [slot_for_test(), slot_for_test()]
}

pub(super) fn background() -> bool {
    BIND.with_borrow(|slot| slot.as_ref().is_some_and(|bind| bind.background))
}

pub(super) fn deadline() -> Option<Instant> {
    BIND.with_borrow_mut(|slot| {
        let bind = slot.as_mut()?;
        Some(
            *bind
                .deadline
                .get_or_insert_with(|| Instant::now() + FOREGROUND),
        )
    })
}

pub fn expired() -> bool {
    deadline().is_some_and(|end| Instant::now() >= end)
}

/// The data layer needs the complete repository roots, not a truncated or
/// subfolder-scoped artifact key. Never infer a Git answer from a path pin.
pub(super) fn retain_family(root: &Path, roots: &str) {
    BIND.with_borrow_mut(|slot| {
        if let Some(bind) = slot {
            bind.family = Some((root.to_owned(), roots.to_owned()));
        }
    });
}

pub(super) fn retained_family(root: &Path) -> Option<String> {
    BIND.with_borrow(|slot| {
        let (bound, roots) = slot.as_ref()?.family.as_ref()?;
        (bound == root).then(|| roots.clone())
    })
}

/// Neither a key nor permission to publish one. Only the admitted bind may
/// reconcile these Git results with current pins, storage and configuration.
pub struct PreparedGit {
    root: PathBuf,
    evidence: Evidence,
    topology: Option<std::process::Output>,
}

enum Evidence {
    Repository(String, RootCommitResolution),
    PlainFolder,
    // There is no safe way to carry history across admission when the
    // repository has inputs the stamp cannot see (e.g. config includes).
    Reprobe,
}

impl PreparedGit {
    /// Standing maintenance has no new session to admit on a failed probe.
    /// In particular, do not repeat an unstamped walk under the record lock.
    pub fn probe_standing(root: PathBuf) -> Option<Arc<Self>> {
        let git = Self::probe(root, Instant::now() + BACKGROUND)?;
        match git.evidence {
            Evidence::Reprobe | Evidence::Repository(_, RootCommitResolution::Failed(_)) => None,
            _ => Some(Arc::new(git)),
        }
    }

    /// A pure probe: no identity record lock, legacy memo, or database access.
    pub fn probe(root: PathBuf, retry_until: Instant) -> Option<Self> {
        let now = Instant::now();
        if now >= retry_until {
            return None;
        }
        let end = retry_until.min(now + BACKGROUND);
        scoped(
            Bind {
                background: true,
                deadline: Some(end),
                ..Default::default()
            },
            || {
                let stamp = repository_identity_stamp(&root);
                if stamp.is_none() && !crate::git_probe::repository_absence_confirmed(&root) {
                    // Don't spend a 90-second walk on an answer we must discard.
                    return Some(Self {
                        root,
                        evidence: Evidence::Reprobe,
                        topology: None,
                    });
                }
                let topology = match crate::git_probe::worktree_dirs_until(&root, end) {
                    Err(error) if error.kind() == std::io::ErrorKind::TimedOut => return None,
                    result => result.ok(),
                };
                let roots = super::repo_root_commit_with_retry_profiled(
                    &root,
                    &mut ArtifactCacheKeyTimings::default(),
                );
                if matches!(
                    roots,
                    RootCommitResolution::TimedOut | RootCommitResolution::Cancelled
                ) || stamp != repository_identity_stamp(&root)
                    || Instant::now() >= end
                {
                    return None;
                }
                let evidence = match stamp {
                    Some(stamp) => Evidence::Repository(stamp, roots),
                    None if matches!(roots, RootCommitResolution::NotARepo)
                        && topology
                            .as_ref()
                            .is_some_and(|output| !output.status.success())
                        && crate::git_probe::repository_absence_confirmed(&root) =>
                    {
                        Evidence::PlainFolder
                    }
                    None => return None,
                };
                Some(Self {
                    root,
                    evidence,
                    topology,
                })
            },
        )
    }

    pub fn replay<T>(self: &Arc<Self>, run: impl FnOnce() -> T) -> T {
        scoped(
            Bind {
                // Share the clock with the standing handoff, not the evidence.
                deadline: deadline(),
                prepared: Some(self.clone()),
                ..Default::default()
            },
            run,
        )
    }
}

fn prepared() -> Option<Arc<PreparedGit>> {
    BIND.with_borrow(|slot| slot.as_ref()?.prepared.clone())
}

pub fn replaying() -> bool {
    BIND.with_borrow(|slot| slot.as_ref().is_some_and(|bind| bind.prepared.is_some()))
}

/// Re-resolve the request's original spelling at admission. In particular,
/// never follow a retargeted alias into a different checkout on a retry.
pub fn replay_target_matches(canonical: Option<&Path>) -> bool {
    prepared().is_none_or(|git| {
        canonical == Some(git.root.as_path())
            && match &git.evidence {
                Evidence::Repository(stamp, _) => {
                    repository_identity_stamp(&git.root).as_ref() == Some(stamp)
                }
                Evidence::PlainFolder => crate::git_probe::repository_absence_confirmed(&git.root),
                Evidence::Reprobe => true,
            }
    })
}

pub fn worktree_dirs(root: &Path) -> Option<std::process::Output> {
    if let Some(git) = prepared() {
        if root == git.root && !matches!(git.evidence, Evidence::Reprobe) {
            return git.topology.clone();
        }
    }
    let end = deadline().unwrap_or_else(|| Instant::now() + FOREGROUND);
    crate::git_probe::worktree_dirs_until(root, end).ok()
}

pub(super) fn prepared_roots(root: &Path) -> std::io::Result<Option<RootCommitResolution>> {
    let Some(git) = prepared() else {
        return Ok(None);
    };
    if root != git.root || super::root_commit_probe_cancelled() {
        return Err(std::io::ErrorKind::Interrupted.into());
    }
    let (expected, roots) = match &git.evidence {
        Evidence::Reprobe => return Ok(None),
        Evidence::PlainFolder => {
            if !crate::git_probe::repository_absence_confirmed(root)
                || super::root_commit_probe_cancelled()
            {
                return Err(std::io::ErrorKind::Interrupted.into());
            }
            super::remember_plain_folder(root);
            return Ok(Some(RootCommitResolution::NotARepo));
        }
        Evidence::Repository(expected, roots) => (expected, roots),
    };
    let Some((digest, stamp)) = super::repository_stamp_with_history(root) else {
        return Err(std::io::ErrorKind::Interrupted.into());
    };
    if &digest != expected || super::root_commit_probe_cancelled() {
        return Err(std::io::ErrorKind::Interrupted.into());
    }
    // The admitted replay's data checkout opens on the next tail turn, not
    // necessarily on this thread. Hand the verified roots to its existing
    // stamp-checked cache; never hand it the scoped artifact key instead.
    if let RootCommitResolution::Commit(roots) = roots {
        super::root_commit_cache()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(root.to_owned(), Some((stamp, roots.clone())));
    }
    Ok(Some(roots.clone()))
}
