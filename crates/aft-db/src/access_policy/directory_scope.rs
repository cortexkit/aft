//! Bounded directory-consent scope probing, independent of the daemon transport.
use super::{AccessGrant, AccessOperation, GrantKind};
#[cfg(any(test, feature = "test-support"))]
use std::sync::atomic::{AtomicU64, Ordering};
use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::{Arc, LazyLock},
    time::{Duration, Instant},
};

mod choices;
pub use choices::{file_folder_choices, recheck_folder_choice};

/// Offer a file ask's immediate directory, for reads and writes alike, only
/// when that directory passes `probe_directory_scope_with`: it is not the home
/// folder, a home ancestor, a root-level or volume-level folder, or a protected
/// system tree (including nested system folders). macOS per-user temporary
/// trees remain eligible. Unknown home/volume identity stays file-only.
///
/// A network folder that nobody allowed yet gets no look at all, so only the
/// asked path is offered there.
pub fn directory_scope(grant: &AccessGrant) -> AccessGrant {
    if aft_base::network_share::outside_allowance(&grant.path) {
        return grant.clone();
    }
    #[cfg(any(test, feature = "test-support"))]
    if let Some(answer) = TEST_PROBE_ANSWER.get() {
        return directory_scope_with_probe(grant, |_, _| answer);
    }
    directory_scope_with(grant, directory_is_root_alias)
}

/// New worker read cards may offer the nearest repository, but never bypass
/// the directory eligibility checks or reinterpret a previously offered scope.
pub fn worker_read_scope(grant: &AccessGrant) -> AccessGrant {
    if grant.operation != AccessOperation::Read {
        return directory_scope(grant);
    }
    repository_or_folder_scope(grant)
}

/// A main agent's read or write card can name the nearest eligible repository.
/// Only main agents keep the temp guards under a whole shared temp grant.
pub fn head_file_scope(grant: &AccessGrant) -> AccessGrant {
    if grant.kind != GrantKind::File || aft_base::network_share::outside_allowance(&grant.path) {
        return grant.clone();
    }
    let Some(parent) = grant.path.parent() else {
        return grant.clone();
    };
    #[cfg(unix)]
    if super::temp::is_shared_root(parent) {
        let deadline = Instant::now() + directory_scope_probe_budget();
        let Some(permit) = DIRECTORY_SCOPE_PROBE_LIMITER.acquire_until(deadline) else {
            return grant.clone();
        };
        let eligible = crate::bounded_io::run(parent, Some(deadline), move |directory| {
            let _permit = permit;
            Ok(shared_temp_directory_is_eligible(&directory))
        });
        return if matches!(eligible, Ok(true)) {
            AccessGrant {
                path: parent.to_path_buf(),
                kind: GrantKind::Subtree,
                operation: grant.operation,
            }
        } else {
            grant.clone()
        };
    }
    // Missing folders can appear at any time. Probe them fresh rather than
    // sharing an eligibility answer with the existing-directory-only callers.
    let deadline = Instant::now() + directory_scope_probe_budget();
    let Some(permit) = DIRECTORY_SCOPE_PROBE_LIMITER.acquire_until(deadline) else {
        return grant.clone();
    };
    let scope = crate::bounded_io::run(parent, Some(deadline), move |directory| {
        let _permit = permit;
        Ok(scope_home().and_then(|home| {
            head_folder_at_home(&directory, &home, directory_is_root_alias)
                .ok()
                .flatten()
        }))
    });
    match scope {
        Ok(Some(path)) if Instant::now() < deadline => AccessGrant {
            path,
            kind: GrantKind::Subtree,
            operation: grant.operation,
        },
        _ => grant.clone(),
    }
}

fn head_folder_at_home(
    directory: &Path,
    home: &Path,
    root_alias_check: impl Fn(&Path, &Path) -> Option<bool>,
) -> Result<Option<PathBuf>, &'static str> {
    let repository = try_repository_scope(directory, |ancestor| {
        choices::eligible_as_shown_with(ancestor, home, &root_alias_check)
    })?;
    if repository.is_some() {
        return Ok(repository);
    }
    Ok(
        choices::eligible_as_shown_with(directory, home, root_alias_check)?
            .then(|| directory.to_path_buf()),
    )
}

#[cfg(unix)]
fn shared_temp_directory_is_eligible(directory: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;

    // The usual root-level and system-tree exclusions would reject these
    // exact paths, but a shared temp name must not point at home or above it.
    let resolved = crate::policy_path::policy_path(directory);
    let Some(home) = scope_home() else {
        return false;
    };
    let Ok(candidate) = std::fs::metadata(&resolved) else {
        return false;
    };
    super::temp::is_shared_root(&resolved)
        && candidate.is_dir()
        && !home.starts_with(&resolved)
        && home.ancestors().all(|ancestor| {
            std::fs::metadata(ancestor)
                .is_ok_and(|entry| (entry.dev(), entry.ino()) != (candidate.dev(), candidate.ino()))
        })
}

fn repository_or_folder_scope(grant: &AccessGrant) -> AccessGrant {
    let folder = directory_scope(grant);
    if grant.kind != GrantKind::File || aft_base::network_share::outside_allowance(&grant.path) {
        return folder;
    }
    let Some(parent) = grant.path.parent() else {
        return folder;
    };
    let deadline = Instant::now() + directory_scope_probe_budget();
    let Some(permit) = DIRECTORY_SCOPE_PROBE_LIMITER.acquire_until(deadline) else {
        return folder;
    };
    let repository = crate::bounded_io::run(parent, Some(deadline), move |directory| {
        let _permit = permit;
        Ok(repository_scope_with(&directory, |ancestor| {
            probe_directory_scope_with(ancestor, directory_is_root_alias) == Ok(true)
        }))
    });
    match repository {
        Ok(Some(path)) => AccessGrant {
            path,
            kind: GrantKind::Subtree,
            operation: grant.operation,
        },
        _ => folder,
    }
}

test_support_visibility! {
pub(crate) fn repository_scope_with(
    directory: &Path,
    eligible: impl Fn(&Path) -> bool,
) -> Option<PathBuf> {
    try_repository_scope(directory, |ancestor| Ok(eligible(ancestor))).ok().flatten()
}
}

fn try_repository_scope(
    directory: &Path,
    eligible: impl Fn(&Path) -> DirectoryScopeAnswer,
) -> Result<Option<PathBuf>, &'static str> {
    for ancestor in directory.ancestors() {
        match std::fs::symlink_metadata(ancestor.join(".git")) {
            Ok(entry) if entry.is_dir() || entry.is_file() => {
                // Stop at the nearest repository even if it is ineligible:
                // a home repository must not select an outer repository.
                return Ok(eligible(ancestor)?.then(|| ancestor.to_path_buf()));
            }
            Ok(_) => return Ok(None),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => return Err("repository probe unavailable"),
        }
    }
    Ok(None)
}

pub(crate) const DIRECTORY_SCOPE_PROBE_BUDGET: Duration = Duration::from_millis(250);
#[cfg(any(test, feature = "test-support"))]
pub static DIRECTORY_SCOPE_PROBE_OVERRIDE_MS: AtomicU64 = AtomicU64::new(0);

#[rustfmt::skip]
test_support_visibility! {
pub(crate) fn directory_scope_probe_budget() -> Duration {
    #[cfg(any(test, feature = "test-support"))]
    {
        let ms = DIRECTORY_SCOPE_PROBE_OVERRIDE_MS.load(Ordering::SeqCst);
        if ms > 0 {
            return Duration::from_millis(ms);
        }
    }
    DIRECTORY_SCOPE_PROBE_BUDGET
}
}

#[rustfmt::skip]
test_support_visibility! {
pub(crate) const DIRECTORY_SCOPE_MEMO_TTL: Duration = Duration::from_secs(60);
}
pub(crate) type DirectoryScopeAnswer = Result<bool, &'static str>;

#[cfg(any(test, feature = "test-support"))]
thread_local! {
    static TEST_PROBE_ANSWER: std::cell::Cell<Option<DirectoryScopeAnswer>> = const { std::cell::Cell::new(None) };
}

/// Supply an answer for fresh directory probes on this thread. The normal
/// memo still applies, so tests should use a directory unique to the fixture.
#[cfg(any(test, feature = "test-support"))]
pub fn with_directory_scope_probe_answer<T>(
    answer: Result<bool, &'static str>,
    run: impl FnOnce() -> T,
) -> T {
    struct Restore(Option<DirectoryScopeAnswer>);
    impl Drop for Restore {
        fn drop(&mut self) {
            TEST_PROBE_ANSWER.set(self.0);
        }
    }
    let _restore = Restore(TEST_PROBE_ANSWER.replace(Some(answer)));
    run()
}

#[rustfmt::skip]
test_support_visibility! {
#[derive(Default)]
pub(crate) struct DirectoryScopeProbe {
    #[cfg(any(test, feature = "test-support"))]
    pub answer: std::sync::Mutex<Option<(Instant, DirectoryScopeAnswer)>>,
    #[cfg(not(any(test, feature = "test-support")))]
    pub(crate) answer: std::sync::Mutex<Option<(Instant, DirectoryScopeAnswer)>>,
    pub(crate) ready: std::sync::Condvar,
}
}

impl DirectoryScopeProbe {
    pub(crate) fn reusable(&self) -> bool {
        self.answer
            .lock()
            .unwrap()
            .as_ref()
            .is_none_or(|(at, answer)| answer.is_ok() && at.elapsed() < DIRECTORY_SCOPE_MEMO_TTL)
    }

    pub(crate) fn wait(&self, deadline: Instant) -> DirectoryScopeAnswer {
        let answer = self.answer.lock().unwrap();
        let (answer, _) = self
            .ready
            .wait_timeout_while(
                answer,
                deadline.saturating_duration_since(Instant::now()),
                |answer| answer.is_none(),
            )
            .unwrap();
        answer
            .filter(|(at, _)| *at <= deadline)
            .map(|(_, answer)| answer)
            .unwrap_or(Err("shared directory probe timed out"))
    }

    pub(crate) fn finish(&self, result: DirectoryScopeAnswer) {
        *self.answer.lock().unwrap() = Some((Instant::now(), result));
        self.ready.notify_all();
    }
}

#[rustfmt::skip]
test_support_visibility! {
pub(crate) const DIRECTORY_SCOPE_MISSING_LOG_CAP: usize = 4_096;
}

#[rustfmt::skip]
test_support_visibility! {
#[derive(Default)]
pub(crate) struct DirectoryScopeProbes {
    #[cfg(any(test, feature = "test-support"))]
    pub probes: HashMap<PathBuf, Arc<DirectoryScopeProbe>>,
    #[cfg(not(any(test, feature = "test-support")))]
    pub(crate) probes: HashMap<PathBuf, Arc<DirectoryScopeProbe>>,
    #[cfg(any(test, feature = "test-support"))]
    pub logged: HashMap<(PathBuf, &'static str), Instant>,
    #[cfg(not(any(test, feature = "test-support")))]
    pub(crate) logged: HashMap<(PathBuf, &'static str), Instant>,
    #[cfg(any(test, feature = "test-support"))]
    pub missing_logged: std::collections::HashSet<PathBuf>,
    #[cfg(not(any(test, feature = "test-support")))]
    pub(crate) missing_logged: std::collections::HashSet<PathBuf>,
    #[cfg(any(test, feature = "test-support"))]
    pub last_pruned: Option<Instant>,
    #[cfg(not(any(test, feature = "test-support")))]
    pub(crate) last_pruned: Option<Instant>,
}
}

impl DirectoryScopeProbes {
    pub(crate) fn get(&mut self, directory: &Path) -> (Arc<DirectoryScopeProbe>, bool) {
        if self
            .last_pruned
            .is_none_or(|at| at.elapsed() >= DIRECTORY_SCOPE_MEMO_TTL)
        {
            self.probes.retain(|_, probe| probe.reusable());
            self.logged
                .retain(|_, at| at.elapsed() < DIRECTORY_SCOPE_MEMO_TTL);
            self.last_pruned = Some(Instant::now());
        }
        // Ask grants already contain canonical policy identities. Do not resolve
        // the candidate again outside the bounded filesystem helper.
        if let Some(probe) = self.probes.get(directory).filter(|probe| probe.reusable()) {
            return (Arc::clone(probe), false);
        }
        let probe = Arc::new(DirectoryScopeProbe::default());
        self.probes
            .insert(directory.to_path_buf(), Arc::clone(&probe));
        (probe, true)
    }

    #[rustfmt::skip]
    test_support_visibility! {
pub(crate) fn note_fallback(&mut self, directory: &Path, reason: &'static str) -> bool {
        if reason == "directory does not exist" {
            if self.missing_logged.contains(directory) {
                return false;
            }
            // Bound vanished-scope log history in the long-lived daemon.
            // A new scope clears the full set; older scopes may then log again.
            if self.missing_logged.len() >= DIRECTORY_SCOPE_MISSING_LOG_CAP {
                self.missing_logged.clear();
            }
            return self.missing_logged.insert(directory.to_path_buf());
        }
        match self.logged.entry((directory.to_path_buf(), reason)) {
            std::collections::hash_map::Entry::Occupied(mut entry) => {
                if entry.get().elapsed() < DIRECTORY_SCOPE_MEMO_TTL {
                    return false;
                }
                entry.insert(Instant::now());
            }
            std::collections::hash_map::Entry::Vacant(entry) => {
                entry.insert(Instant::now());
            }
        }
        true
    }

}
}

#[rustfmt::skip]
test_support_visibility! {
pub(crate) static DIRECTORY_SCOPE_PROBES: LazyLock<std::sync::Mutex<DirectoryScopeProbes>> =
    LazyLock::new(|| std::sync::Mutex::new(DirectoryScopeProbes::default()));
}

#[rustfmt::skip]
test_support_visibility! {
pub(crate) fn directory_scope_with<F>(grant: &AccessGrant, root_alias_check: F) -> AccessGrant
where
    F: Fn(&Path, &Path) -> Option<bool> + Send + Sync + 'static,
{
    directory_scope_with_probe(grant, |parent, deadline| {
        let result = if let Some(permit) = DIRECTORY_SCOPE_PROBE_LIMITER.acquire_until(deadline) {
            // Keep the slot with filesystem work even after its caller times
            // out, so stalled probes cannot exhaust the shared helper pool.
            crate::bounded_io::run(parent, Some(deadline), move |directory| {
                let _permit = permit;
                Ok(probe_directory_scope_with(&directory, root_alias_check))
            })
            .unwrap_or(Err(
                "directory probe timed out or filesystem helper unavailable",
            ))
        } else {
            Err("directory probe permit timed out")
        };
        // Only an answer delivered within this request's budget is memoized;
        // a helper completing after timeout cannot populate the memo later.
        if Instant::now() <= deadline {
            result
        } else {
            Err("directory probe timed out")
        }
    })
}
}

#[rustfmt::skip]
test_support_visibility! {
pub(crate) fn directory_scope_with_probe(
    grant: &AccessGrant,
    run_probe: impl FnOnce(&Path, Instant) -> DirectoryScopeAnswer,
) -> AccessGrant {
    let deadline = Instant::now() + directory_scope_probe_budget();
    if grant.kind != GrantKind::File {
        return grant.clone();
    }
    let Some(parent) = grant.path.parent() else {
        return grant.clone();
    };
    // One eligibility answer per directory serves read and write asks alike:
    // the directory either may be offered as a whole or it may not.
    let (probe, leader) = DIRECTORY_SCOPE_PROBES.lock().unwrap().get(parent);
    let answer = if leader {
        let result = run_probe(parent, deadline);
        probe.finish(result);
        result
    } else {
        probe.wait(deadline)
    };
    match answer {
        Ok(true) => AccessGrant {
            path: parent.to_path_buf(),
            kind: GrantKind::Subtree,
            operation: grant.operation,
        },
        Ok(false) => grant.clone(),
        Err(reason) => {
            let should_log = DIRECTORY_SCOPE_PROBES
                .lock()
                .unwrap()
                .note_fallback(parent, reason);
            if should_log {
                log_directory_scope_fallback(parent, reason);
            }
            grant.clone()
        }
    }
}
}

#[rustfmt::skip]
test_support_visibility! {
pub(crate) fn log_directory_scope_fallback(parent: &Path, reason: &str) {
    // Scratch directories may be removed after their command exits, before
    // consent can offer a wider grant. The original file grant is still safe.
    if reason == "directory does not exist" {
        crate::slog_info!(
            "consent directory scope fell back to file-only for {}: {reason}",
            parent.display()
        );
    } else {
        crate::slog_warn!(
            "consent directory scope fell back to file-only for {}: {reason}",
            parent.display()
        );
    }
}
}

pub(crate) fn probe_directory_scope_with(
    parent: &Path,
    root_alias_check: impl Fn(&Path, &Path) -> Option<bool>,
) -> DirectoryScopeAnswer {
    let home = scope_home().ok_or("home identity unknown")?;
    probe_directory_scope_at_home(parent, &home, root_alias_check)
}

fn scope_home() -> Option<PathBuf> {
    crate::environment::non_empty_os_var("HOME")
        .or_else(|| crate::environment::non_empty_os_var("USERPROFILE"))
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .map(|path| {
            #[cfg(all(any(test, feature = "test-support"), unix))]
            crate::bounded_io::stall_helper_if_requested(&path);
            crate::policy_path::policy_path(&path)
        })
}

test_support_visibility! {
pub(crate) fn probe_directory_scope_at_home(
    parent: &Path,
    home: &Path,
    root_alias_check: impl Fn(&Path, &Path) -> Option<bool>,
) -> DirectoryScopeAnswer {
    // statfs and stat fail on a directory that is gone, such as task scratch
    // that cleanup removed after its command exited. Name that cause instead
    // of reporting it as an unknown volume.
    if matches!(std::fs::symlink_metadata(parent), Err(error) if error.kind() == std::io::ErrorKind::NotFound)
    {
        return Err("directory does not exist");
    }
    let (volume, _) = crate::volume::volume_anchor(parent).ok_or("volume identity unknown")?;
    let volume = crate::policy_path::policy_path(&volume);
    let root = parent.ancestors().last().unwrap_or(parent);
    if !directory_scope_is_narrow(parent, home, &volume) {
        return Ok(false);
    }
    if directory_is_protected_alias(parent, home, &volume)
        .ok_or("protected alias identity unknown")?
    {
        return Ok(false);
    }
    if root_alias_check(parent, root).ok_or("root alias identity unknown or scan unavailable")? {
        return Ok(false);
    }
    if root != volume
        && root_alias_check(parent, &volume)
            .ok_or("volume alias identity unknown or scan unavailable")?
    {
        return Ok(false);
    }
    Ok(true)
}
}

#[rustfmt::skip]
test_support_visibility! {
pub(crate) use crate::path_identity::{directory_is_protected_alias, directory_scope_is_narrow};
}

/// A canonical directory can still be a root-level alias, such as /etc pointing
/// to /private/etc. Only resolvable aliases have a target identity to compare.
/// Reverse aliases cannot be recovered from the candidate's canonical path.
/// Give their enumeration a separate helper and one process-wide slot: unknown
/// or busy scans must never widen a file grant.
pub(crate) const ROOT_ALIAS_SCAN_BUDGET: Duration = Duration::from_millis(250);

#[rustfmt::skip]
test_support_visibility! {
pub(crate) struct ScopeProbeLimiter {
    #[cfg(any(test, feature = "test-support"))]
    pub in_flight: Arc<std::sync::atomic::AtomicBool>,
    #[cfg(not(any(test, feature = "test-support")))]
    pub(crate) in_flight: Arc<std::sync::atomic::AtomicBool>,
    pub(crate) available: Arc<(std::sync::Mutex<()>, std::sync::Condvar)>,
}
}

impl ScopeProbeLimiter {
    #[rustfmt::skip]
    test_support_visibility! {
pub(crate) fn new() -> Self {
        Self {
            in_flight: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            available: Arc::default(),
        }
    }
}

    #[rustfmt::skip]
    test_support_visibility! {
pub(crate) fn try_acquire(&self) -> Option<ScopeProbePermit> {
        self.in_flight
            .compare_exchange(
                false,
                true,
                std::sync::atomic::Ordering::AcqRel,
                std::sync::atomic::Ordering::Acquire,
            )
            .ok()
            .map(|_| ScopeProbePermit(Arc::clone(&self.in_flight), Arc::clone(&self.available)))
    }
}

    pub(crate) fn acquire_until(&self, deadline: Instant) -> Option<ScopeProbePermit> {
        let (mutex, available) = &*self.available;
        let mut guard = mutex.lock().unwrap();
        loop {
            let remaining = deadline.checked_duration_since(Instant::now())?;
            if let Some(permit) = self.try_acquire() {
                return Some(permit);
            }
            (guard, _) = available.wait_timeout(guard, remaining).unwrap();
        }
    }

    #[rustfmt::skip]
    test_support_visibility! {
pub(crate) fn scan<F>(&self, scan: F) -> Option<bool>
    where
        F: FnOnce() -> Option<bool> + Send + 'static,
    {
        let permit = self.try_acquire()?;

        let (sender, receiver) = std::sync::mpsc::sync_channel(1);
        let spawned = std::thread::Builder::new()
            .name("aft-root-alias-scan".into())
            .spawn(move || {
                let result = scan();
                drop(permit);
                let _ = sender.send(result);
            });
        // A failed spawn drops the closure and its permit, which releases the
        // slot; clearing it here too could release a newer caller's slot.
        if spawned.is_err() {
            return None;
        }

        receiver.recv_timeout(ROOT_ALIAS_SCAN_BUDGET).ok().flatten()
    }

}
}

#[rustfmt::skip]
test_support_visibility! {
pub(crate) struct ScopeProbePermit(
    Arc<std::sync::atomic::AtomicBool>,
    Arc<(std::sync::Mutex<()>, std::sync::Condvar)>,
);
}

impl Drop for ScopeProbePermit {
    fn drop(&mut self) {
        let (mutex, available) = &*self.1;
        let _guard = mutex.lock().unwrap();
        self.0.store(false, std::sync::atomic::Ordering::Release);
        available.notify_all();
    }
}

#[rustfmt::skip]
test_support_visibility! {
pub(crate) static DIRECTORY_SCOPE_PROBE_LIMITER: LazyLock<ScopeProbeLimiter> =
    LazyLock::new(ScopeProbeLimiter::new);
}
pub(crate) static ROOT_ALIAS_SCAN_LIMITER: LazyLock<ScopeProbeLimiter> =
    LazyLock::new(ScopeProbeLimiter::new);

#[rustfmt::skip]
test_support_visibility! {
pub(crate) fn directory_is_root_alias(directory: &Path, root: &Path) -> Option<bool> {
    let directory = directory.to_path_buf();
    let root = root.to_path_buf();
    ROOT_ALIAS_SCAN_LIMITER.scan(move || scan_root_alias(&directory, &root))
}
}

pub(crate) fn scan_root_alias(directory: &Path, root: &Path) -> Option<bool> {
    for entry in std::fs::read_dir(root).ok()? {
        let entry = entry.ok()?;
        if entry.file_type().ok()?.is_symlink() {
            let Ok(target) = entry.path().canonicalize() else {
                continue;
            };
            if crate::policy_path::policy_path(&target) == directory {
                return Some(true);
            }
        }
    }
    Some(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn head_missing_scope_does_not_change_the_shared_memo_or_survive_creation_as_a_file() {
        let sandbox = tempfile::tempdir().unwrap();
        let parent = crate::policy_path::policy_path(sandbox.path()).join("missing");
        let grant = AccessGrant {
            path: parent.join("document.txt"),
            kind: GrantKind::File,
            operation: AccessOperation::Write,
        };
        assert_eq!(directory_scope(&grant), grant);
        assert_eq!(head_file_scope(&grant).path, parent);
        assert_eq!(worker_read_scope(&grant), grant);
        std::fs::write(&parent, "not a directory").unwrap();
        assert_eq!(head_file_scope(&grant), grant);
    }

    #[cfg(unix)]
    #[test]
    fn shared_temp_scope_offers_only_exact_shared_roots_to_heads() {
        for root in ["/tmp", "/private/tmp", "/var/tmp", "/private/var/tmp"] {
            let root = Path::new(root);
            assert!(super::super::temp::is_shared_root(root));
            assert!(!super::super::temp::is_shared_root(root.parent().unwrap()));
            assert!(!super::super::temp::is_shared_root(&root.join("other")));
            for operation in [AccessOperation::Read, AccessOperation::Write] {
                let file = AccessGrant {
                    path: root.join("aft-uncreated-scope-test.txt"),
                    kind: GrantKind::File,
                    operation,
                };
                let head = head_file_scope(&file);
                if root.is_dir() {
                    assert_eq!(
                        head,
                        AccessGrant {
                            path: root.to_path_buf(),
                            kind: GrantKind::Subtree,
                            operation
                        }
                    );
                } else {
                    assert_eq!(head, file);
                }
                assert_eq!(worker_read_scope(&file), file);
            }
        }
        for parent in [
            scope_home().unwrap(),
            crate::policy_path::policy_path(Path::new("/etc")),
        ] {
            for operation in [AccessOperation::Read, AccessOperation::Write] {
                let file = AccessGrant {
                    path: parent.join("aft-uncreated-scope-test.txt"),
                    kind: GrantKind::File,
                    operation,
                };
                assert_eq!(head_file_scope(&file), file);
            }
        }
    }

    #[test]
    fn root_level_file_read_approval_keeps_exact_file_scope() {
        let cwd = std::env::current_dir().unwrap();
        let root = cwd.ancestors().last().unwrap();
        let home = root.join("aft-test-home").join("user");
        assert_eq!(
            probe_directory_scope_at_home(root, &home, |_, _| Some(false)),
            Ok(false)
        );

        let grant = AccessGrant {
            path: root.join("aft-test-read.txt"),
            kind: GrantKind::File,
            operation: AccessOperation::Read,
        };
        assert_eq!(directory_scope(&grant), grant);
    }
}
