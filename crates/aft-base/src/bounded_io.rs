//! Bound first access to a protection/filesystem boundary, not every file read.
//!
//! A request probes each directory once. Ordinary files in accessible local
//! directories stay on the caller's hot path. Network/removable/unknown volumes
//! and symlinks retain per-file isolation. Helpers own no actor or epoch guard.
use std::any::Any;
use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::io::{self, Read};
use std::path::{Path, PathBuf};
#[cfg(any(test, feature = "test-support"))]
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
#[cfg(any(test, feature = "test-support"))]
use std::sync::LazyLock;
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant};

use crate::protocol::Response;

pub const IO_BUDGET: Duration = Duration::from_secs(5);
/// Wall-clock budget for grep/glob index-unavailable fallback walks on the dispatch thread.
pub const FALLBACK_WALK_BUDGET: Duration = Duration::from_secs(10);
pub(crate) const WALK_PARTIAL_GAP: &str =
    "Directory walk reached its time budget; only examined entries are reported.";
/// Request budget for a mutation's path checks when no caller budget exists.
/// It matches the budget agent tool calls already run under, so a native
/// request and a tool call wait equally long for a helper to be scheduled.
pub(crate) const MUTATION_BUDGET: Duration = Duration::from_secs(25);
const MAX_IO_THREADS: usize = 64;
const IO_POOL_SIZE: usize = 8;
static NEXT_BUDGET: AtomicU64 = AtomicU64::new(1);
static HELPERS: OnceLock<Arc<Limiter>> = OnceLock::new();
#[cfg(any(test, feature = "test-support"))]
pub static THREAD_SPAWNS: AtomicUsize = AtomicUsize::new(0);
#[cfg(any(test, feature = "test-support"))]
#[derive(Default)]
pub struct Measurements {
    pub(crate) dispatches: AtomicUsize,
    pub round_trips: AtomicUsize,
    pub directory_probes: AtomicUsize,
    pub traversal_probes: AtomicUsize,
}

#[cfg(any(test, feature = "test-support"))]
#[doc(hidden)]
pub mod content_calls {
    use std::cell::Cell;

    #[derive(Clone, Copy)]
    pub enum Call {
        Open,
        PathStat,
        HandleStat,
    }

    thread_local! {
        static COUNTS: Cell<Option<[usize; 3]>> = const { Cell::new(None) };
    }

    pub fn record(call: Call) {
        COUNTS.with(|slot| {
            if let Some(mut counts) = slot.get() {
                counts[call as usize] += 1;
                slot.set(Some(counts));
            }
        });
    }

    /// Count file opens, path stats and handle stats on this thread.
    pub fn count(run: impl FnOnce()) -> [usize; 3] {
        struct Reset(Option<[usize; 3]>);
        impl Drop for Reset {
            fn drop(&mut self) {
                COUNTS.set(self.0);
            }
        }
        let _reset = Reset(COUNTS.replace(Some([0; 3])));
        run();
        COUNTS.get().unwrap()
    }
}

#[derive(Clone, Debug)]
struct Failure {
    code: &'static str,
    message: String,
}
impl std::fmt::Display for Failure {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.message)
    }
}
impl std::error::Error for Failure {}

/// Keep admission timeouts distinct when callers turn I/O errors into responses.
pub fn timeout_code(error: &io::Error) -> &'static str {
    error
        .get_ref()
        .and_then(|error| error.downcast_ref::<Failure>())
        .map_or("read_blocked", |failure| failure.code)
}

#[derive(Clone)]
struct ProbeError {
    kind: io::ErrorKind,
    message: String,
    raw_os_error: Option<i32>,
    failure: Option<Failure>,
}
impl ProbeError {
    fn from(error: &io::Error) -> Self {
        Self {
            kind: error.kind(),
            message: error.to_string(),
            raw_os_error: error.raw_os_error(),
            failure: error
                .get_ref()
                .and_then(|error| error.downcast_ref::<Failure>())
                .cloned(),
        }
    }
    fn error(&self) -> io::Error {
        if let Some(failure) = &self.failure {
            return io::Error::new(self.kind, failure.clone());
        }
        self.raw_os_error
            .map(io::Error::from_raw_os_error)
            .unwrap_or_else(|| io::Error::new(self.kind, self.message.clone()))
    }
}
#[derive(Clone, Copy)]
struct Access {
    direct: bool,
}
struct Probe {
    state: Mutex<ProbeState>,
    ready: Condvar,
    activity: Mutex<ProbeActivity>,
}
#[derive(Default)]
struct ProbeActivity {
    path: Option<PathBuf>,
    #[cfg(unix)]
    floor_check: Option<PathBuf>,
    progress: Option<Instant>,
    walking: bool,
    cancelled: Option<Arc<AtomicBool>>,
}
struct ProbeState {
    result: Option<Result<Access, ProbeError>>,
    deadline: Instant,
    started: Option<Instant>,
}
impl Probe {
    fn queued(deadline: Instant) -> Self {
        Self {
            state: Mutex::new(ProbeState {
                result: None,
                deadline,
                started: None,
            }),
            ready: Condvar::new(),
            activity: Mutex::new(ProbeActivity::default()),
        }
    }
    fn set_deadline(&self, deadline: Instant, started: Option<Instant>) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state.deadline = deadline;
        state.started = started;
        self.ready.notify_all();
    }
}
#[derive(Clone)]
pub struct Budget {
    id: u64,
    disclosure_only: bool,
    pub deadline: Instant,
    // A default I/O budget gets back the time that `outside_budget` spends;
    // a caller's deadline doesn't move.
    excludes_waits: bool,
    /// Where the deadline stops when waits are given back: the caller has gone
    /// by then.
    waits_until: Option<Instant>,
    failure: Arc<Mutex<Option<Failure>>>,
    failed: Arc<AtomicBool>,
    walk_partial: Arc<AtomicBool>,
    /// A read stall alone does not mean the walk reached its own deadline.
    walk_time_limit_reached: Arc<AtomicBool>,
    walk_gap: Arc<Mutex<Option<String>>>,
    large_read_skips: Arc<Mutex<SkipCollector>>,
    directories: Arc<Mutex<HashMap<PathBuf, Arc<Probe>>>>,
    traversable: Arc<Mutex<HashSet<PathBuf>>>,
    permissions: Arc<Mutex<Vec<PermissionObservation>>>,
    /// Keep unreadable walk descendants out of `permissions`: consent uses that
    /// list to ask the user to grant access to explicitly named folders.
    walk_permissions:
        Arc<Mutex<std::collections::BTreeMap<PathBuf, std::collections::BTreeSet<PathBuf>>>>,
    walk_guarded:
        Arc<Mutex<std::collections::BTreeMap<PathBuf, std::collections::BTreeSet<PathBuf>>>>,
    #[cfg(target_os = "macos")]
    named_search_starts: Arc<Mutex<Vec<PathBuf>>>,
    walk_names: Arc<Mutex<HashMap<PathBuf, PathBuf>>>,
    walk_root: Option<PathBuf>,
    /// The request's own agent workspace. Parallel readers enter the budget on
    /// threads that know nothing else about the request.
    own_workspace: Option<crate::cortexkit_data::AgentWorkspace>,
    /// What the request's path checks decided, for the same readers.
    call_places: Option<Arc<dyn crate::call_places::CallPlaces>>,
    /// Set once the end of the budget has been kept back for the reply.
    reply_margin_kept: bool,
    #[cfg(any(test, feature = "test-support"))]
    pub measurements: Arc<Measurements>,
    #[cfg(any(test, feature = "test-support"))]
    access_budget: Duration,
    #[cfg(any(test, feature = "test-support"))]
    access_budget_by_path: Arc<HashMap<PathBuf, Duration>>,
}

#[derive(Default)]
struct SkipCollector {
    files: std::collections::BTreeMap<PathBuf, std::collections::BTreeSet<String>>,
    walk_permission_denials: HashMap<PathBuf, String>,
    scopes: usize,
    /// Commands that only name cloud-only files. They can't name a file that is
    /// too large to read whole, so they don't switch that limit on.
    cloud_scopes: usize,
}

impl SkipCollector {
    fn depth(&mut self, only_when_cloud: bool) -> &mut usize {
        if only_when_cloud {
            &mut self.cloud_scopes
        } else {
            &mut self.scopes
        }
    }

    fn is_outermost(&self) -> bool {
        self.scopes == 0 && self.cloud_scopes == 0
    }
}
impl Budget {
    /// Collect skips for native search without adding a request deadline or
    /// sticky read failures. I/O helpers see no budget; parallel readers carry
    /// the disclosure context with `capture` instead.
    pub(crate) fn disclosure_only() -> Self {
        let mut budget = Self::after(IO_BUDGET);
        budget.disclosure_only = true;
        budget
    }
    pub fn capped(&self, deadline: Instant) -> Self {
        let mut budget = self.clone();
        budget.deadline = budget.deadline.min(deadline);
        budget.excludes_waits = false;
        budget
    }
    /// Give the time that `outside_budget` spends back, up to the moment when
    /// the caller stops waiting for its reply.
    #[doc(hidden)]
    pub fn without_waits_until(mut self, reply_deadline: Instant) -> Self {
        self.excludes_waits = true;
        self.waits_until = Some(reply_deadline.max(self.deadline));
        self
    }
    #[doc(hidden)]
    pub fn deadline_before_reply(&self, margin: Duration) -> Instant {
        if self.reply_margin_kept {
            self.deadline
        } else {
            self.deadline.checked_sub(margin).unwrap_or(self.deadline)
        }
    }
    pub fn after(duration: Duration) -> Self {
        Self {
            id: NEXT_BUDGET.fetch_add(1, Ordering::Relaxed),
            disclosure_only: false,
            deadline: Instant::now() + duration,
            excludes_waits: false,
            waits_until: None,
            failure: Arc::new(Mutex::new(None)),
            failed: Arc::new(AtomicBool::new(false)),
            walk_partial: Arc::new(AtomicBool::new(false)),
            walk_time_limit_reached: Arc::new(AtomicBool::new(false)),
            walk_gap: Arc::new(Mutex::new(None)),
            large_read_skips: capture()
                .map(|budget| budget.large_read_skips)
                .unwrap_or_default(),
            directories: Arc::new(Mutex::new(HashMap::new())),
            traversable: Arc::new(Mutex::new(HashSet::new())),
            permissions: Arc::new(Mutex::new(Vec::new())),
            walk_permissions: Arc::default(),
            walk_guarded: Arc::default(),
            #[cfg(target_os = "macos")]
            named_search_starts: Arc::default(),
            walk_names: Arc::default(),
            walk_root: None,
            own_workspace: crate::project_content::own_agent_workspace(),
            call_places: crate::call_places::current(),
            reply_margin_kept: false,
            #[cfg(any(test, feature = "test-support"))]
            measurements: Arc::new(Measurements::default()),
            #[cfg(any(test, feature = "test-support"))]
            access_budget: IO_BUDGET,
            #[cfg(any(test, feature = "test-support"))]
            access_budget_by_path: Arc::new(HashMap::new()),
        }
    }
    pub fn permissions(&self) -> Vec<PermissionObservation> {
        self.permissions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }
    #[cfg(any(test, feature = "test-support"))]
    pub fn measurements(&self) -> (usize, usize) {
        (
            self.measurements.dispatches.load(Ordering::Relaxed),
            self.measurements.round_trips.load(Ordering::Relaxed),
        )
    }
    #[cfg(any(test, feature = "test-support"))]
    pub fn with_access_budget(mut self, duration: Duration) -> Self {
        self.access_budget = duration;
        self
    }
    #[cfg(all(feature = "test-hooks", any(test, feature = "test-support")))]
    pub fn access_budget_for_test(&self) -> Duration {
        self.access_budget
    }
    #[cfg(all(
        any(test, feature = "test-support"),
        any(target_os = "macos", target_os = "linux")
    ))]
    pub fn with_path_access_budget(mut self, path: &Path, duration: Duration) -> Self {
        Arc::make_mut(&mut self.access_budget_by_path).insert(path.to_path_buf(), duration);
        self
    }
}

#[derive(Clone, Debug)]
pub struct PermissionObservation {
    pub folder: PathBuf,
    pub readable: bool,
}

pub fn name_walk_root(root: &Path, name: &Path) {
    if let Some(budget) = current() {
        budget
            .walk_names
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .entry(crate::path_identity::lexical_normalize(root))
            .or_insert_with(|| name.to_path_buf());
    }
}

fn walk_permission_gap(root: &Path, display_root: &Path, folders: &[PathBuf]) -> String {
    walk_folder_gap(root, display_root, folders, false)
}

fn walk_folder_gap(root: &Path, display_root: &Path, folders: &[PathBuf], guarded: bool) -> String {
    let count = folders.len();
    let mut names = folders
        .iter()
        .take(3)
        .map(|folder| {
            folder
                .strip_prefix(root)
                .ok()
                .filter(|relative| !relative.as_os_str().is_empty())
                .unwrap_or(folder)
                .display()
                .to_string()
        })
        .collect::<Vec<_>>();
    if count > 3 {
        names.push(format!("and {} more", count - 3));
    }
    let (folders, pronoun) = if count == 1 {
        ("folder", "it")
    } else {
        ("folders", "them")
    };
    let reason = if guarded {
        "AFT skipped"
    } else {
        "macOS did not let AFT read"
    };
    let qualifier = if guarded { "macOS-protected " } else { "" };
    let detail = if guarded {
        ""
    } else {
        ", so the result skips "
    };
    let pronoun = if guarded { "" } else { pronoun };
    format!(
        "{reason} {count} {qualifier}{folders} under {}{detail}{pronoun}: {}.",
        display_root.display(),
        names.join(", ")
    )
}

pub(crate) fn note_guarded_walk_skip(root: &Path, folder: &Path) {
    if let Some(budget) = capture() {
        budget
            .walk_guarded
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .entry(root.to_path_buf())
            .or_default()
            .insert(folder.to_path_buf());
    }
}

/// Keep named folders when combining nested search roots.
pub fn name_search_starts(starts: &[PathBuf]) {
    #[cfg(target_os = "macos")]
    if let Some(budget) = capture() {
        *budget
            .named_search_starts
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = starts.to_vec();
    }
    let _ = starts;
}

#[cfg(target_os = "macos")]
pub(crate) fn named_search_starts() -> Vec<PathBuf> {
    capture()
        .map(|budget| {
            budget
                .named_search_starts
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone()
        })
        .unwrap_or_default()
}

#[cfg(test)]
mod walk_permission_gap_tests {
    use super::*;

    #[test]
    fn macos_walk_permission_gap_counts_and_relative_paths() {
        let root = Path::new("/walk");
        let folders = (1..=38)
            .map(|index| root.join(format!("protected-{index}")))
            .collect::<Vec<_>>();
        for (count, expected) in [
            (1, "macOS did not let AFT read 1 folder under /walk, so the result skips it: protected-1."),
            (2, "macOS did not let AFT read 2 folders under /walk, so the result skips them: protected-1, protected-2."),
            (3, "macOS did not let AFT read 3 folders under /walk, so the result skips them: protected-1, protected-2, protected-3."),
            (38, "macOS did not let AFT read 38 folders under /walk, so the result skips them: protected-1, protected-2, protected-3, and 35 more."),
        ] {
            assert_eq!(walk_permission_gap(root, root, &folders[..count]), expected);
        }
    }

    #[test]
    fn macos_walk_permission_gap_preserves_other_gaps_and_is_not_a_card_observation() {
        let mut budget = Budget::after(Duration::from_secs(10));
        budget.walk_root = Some(PathBuf::from("/walk"));
        budget
            .walk_names
            .lock()
            .unwrap()
            .insert(PathBuf::from("/walk"), PathBuf::from("."));
        budget.walk_partial.store(true, Ordering::Release);
        budget
            .walk_time_limit_reached
            .store(true, Ordering::Release);
        with_budget(Some(budget.clone()), || {
            for _ in 0..2 {
                observe_permission(
                    Path::new("/walk/protected"),
                    &Err(io::Error::from_raw_os_error(1)),
                    true,
                );
            }
            assert!(
                budget.permissions().is_empty(),
                "a walk denial must never reach card creation"
            );
            let response = finish_response(Response::success(
                "walk",
                serde_json::json!({"text":"readable.rs\n\nshown 1 of 1 files"}),
            ));
            let response = finish_response(response);
            assert!(response.success);
            assert_eq!(response.data["complete"], false);
            assert_eq!(
                response.data["gaps"],
                serde_json::json!([
                WALK_PARTIAL_GAP,
                "macOS did not let AFT read 1 folder under ., so the result skips it: protected."
            ])
            );
            let text = response.data["text"].as_str().unwrap();
            assert_eq!(text.matches("macOS did not let").count(), 1);
            assert!(text.contains(WALK_PARTIAL_GAP));
            assert!(text.ends_with("shown 1 of 1 files"));
        });
    }

    #[test]
    fn macos_walk_permission_gap_does_not_repeat_generic_skip_rows() {
        let root = Path::new("/walk");
        let mut budget = Budget::after(IO_BUDGET);
        budget.walk_root = Some(root.to_path_buf());
        let error = io::Error::from_raw_os_error(1);
        let reason = error.to_string();
        with_budget(Some(budget), || {
            let response = with_skip_disclosure(|| {
                for index in 0..50 {
                    let folder = root.join(format!("protected-{index:02}"));
                    observe_permission(&folder, &Err(io::Error::from_raw_os_error(1)), true);
                    note_skipped_file(&folder, &reason);
                }
                note_skipped_file(&root.join("protected-00"), "another cause");
                note_skipped_file(&root.join("other.rs"), &reason);
                finish_response(Response::success(
                    "walk",
                    serde_json::json!({"text":"readable.rs"}),
                ))
            });
            let text = response.data["text"].as_str().unwrap();
            assert!(
                text.contains("macOS did not let AFT read 50 folders"),
                "{text}"
            );
            assert!(!text.contains("shown 20 of"), "{text}");
            assert_eq!(
                response.data["skipped_files"],
                serde_json::json!([
                    {"file":root.join("other.rs"), "reason":reason},
                    {"file":root.join("protected-00"), "reason":"another cause"},
                ])
            );
        });
    }
}

fn observe_permission(path: &Path, result: &io::Result<Access>, macos: bool) {
    if !macos {
        return;
    }
    let denied = match result {
        Ok(_) => None,
        Err(error) if error.raw_os_error() == Some(1) => Some(error),
        _ => return,
    };
    if let Some(budget) = current() {
        let folder = permission_folder(path);
        if let Some((root, error)) = budget
            .walk_root
            .as_ref()
            .zip(denied)
            .filter(|(root, _)| folder != **root && folder.starts_with(root))
        {
            budget
                .walk_permissions
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .entry(root.clone())
                .or_default()
                .insert(folder);
            // The folder summary uses the protected folder, but the walker
            // records the failed probe's path and error as a generic skip.
            budget
                .large_read_skips
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .walk_permission_denials
                .insert(path.to_path_buf(), error.to_string());
            return;
        }
        budget
            .permissions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(PermissionObservation {
                folder,
                readable: denied.is_none(),
            });
    }
}

// macOS privacy permissions apply to the enclosing protected folder, not each
// descendant directory.
// This is only a display/deduplication identity; it never changes path policy.
fn permission_folder(path: &Path) -> PathBuf {
    let home = std::env::var_os("HOME").map(PathBuf::from);
    if let Some(home) = home {
        for folder in crate::guarded_search::FOLDERS
            .iter()
            .filter(|folder| !folder.contains('/'))
        {
            let folder = home.join(folder);
            if path.starts_with(&folder) {
                return folder;
            }
        }
    }
    path.to_path_buf()
}

/// The helper only probes access. The caller may mutate only after this returns.
pub fn probe_access(req_id: &str, path: &Path) -> Result<(), Response> {
    // A new target may have several nonexistent ancestors. Probe the nearest
    // existing directory without creating any of those missing components.
    let result = probe_target(path);
    match result {
        Ok(()) => Ok(()),
        Err(error) if missing_probe_target(&error, path, cfg!(windows)) => {
            let mut parent = path.parent();
            while let Some(folder) = parent {
                match probe_directory(folder, None) {
                    Ok(()) => return Ok(()),
                    Err(error) if missing_probe_target(&error, folder, cfg!(windows)) => {
                        parent = folder.parent()
                    }
                    Err(error) => return Err(access_error(req_id, folder, error)),
                }
            }
            Ok(())
        }
        Err(error) => Err(access_error(req_id, path, error)),
    }
}

fn missing_probe_target(error: &io::Error, path: &Path, windows: bool) -> bool {
    error.kind() == io::ErrorKind::NotFound
        // Win32 rejects a literal glob with ERROR_INVALID_NAME (123). Probe its
        // existing ancestor; the handler expands and validates concrete files.
        // Access-denied errors and ordinary invalid names still fail closed.
        || (windows
            && error.raw_os_error() == Some(123)
            && path.components().any(|component| {
                matches!(component, std::path::Component::Normal(name)
                    if name.to_string_lossy().contains(['*', '?', '[', ']', '{', '}']))
            }))
}

fn permission_refusal(req_id: &str, folder: &Path) -> Response {
    let program = crate::pinned_executable::listed_name();
    Response::error_with_data(
        req_id,
        "macos_permission_denied",
        format!(
            "macOS denied access to {}; grant {program} access in System Settings → Privacy & Security, then retry",
            folder.display()
        ),
        serde_json::json!({"folder": folder, "program": program}),
    )
}

#[doc(hidden)]
pub fn access_error(req_id: &str, path: &Path, error: io::Error) -> Response {
    let code = if cfg!(target_os = "macos") && error.raw_os_error() == Some(1) {
        let folder = current()
            .and_then(|budget| {
                budget
                    .permissions()
                    .into_iter()
                    .find(|p| !p.readable)
                    .map(|p| p.folder)
            })
            .unwrap_or_else(|| permission_folder(path.parent().unwrap_or(path)));
        observe_permission(&folder, &Err(io::Error::from_raw_os_error(1)), true);
        return permission_refusal(req_id, &folder);
    } else if error.kind() == io::ErrorKind::TimedOut {
        timeout_code(&error)
    } else {
        "path_access_denied"
    };
    Response::error_with_data(
        req_id,
        code,
        format!("{}: {error}", path.display()),
        serde_json::json!({"path":path,"os_error":error.raw_os_error()}),
    )
}

pub fn finish_response(mut response: Response) -> Response {
    response = finish_response_without_skips(response);
    response
}

/// Redact the recorded failure without clearing it or changing its code.
pub fn redact_failure_message(redact: impl FnOnce(&mut String)) {
    if let Some(budget) = current() {
        let mut failure = budget.failure.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(failure) = failure.as_mut() {
            redact(&mut failure.message);
        }
    }
}

/// A broad scan that already made progress can report its own coverage gap.
/// Clear a read or queue deadline, not access refusals or a blocked operation.
pub fn take_scan_read_deadline() -> bool {
    current().is_some_and(|budget| {
        let mut failure = budget.failure.lock().unwrap_or_else(|e| e.into_inner());
        if failure.as_ref().is_some_and(|error| {
            matches!(
                error.code,
                "read_deadline_exceeded" | "read_io_queue_timeout"
            )
        }) {
            *failure = None;
            budget.failed.store(false, Ordering::Release);
            true
        } else {
            false
        }
    })
}

fn finish_response_without_skips(mut response: Response) -> Response {
    if matches!(
        response.data["code"].as_str(),
        Some("denied_floor" | "path_outside_root" | "access_read_only")
    ) {
        return response;
    }
    if let Some(folder) = current().and_then(|budget| {
        budget
            .permissions()
            .into_iter()
            .find(|p| !p.readable)
            .map(|p| p.folder)
    }) {
        return permission_refusal(&response.id, &folder);
    }
    let error = current().and_then(|budget| {
        budget
            .failure
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    });
    let permission_gaps = capture().map_or_else(Vec::new, |budget| {
        let names = budget.walk_names.lock().unwrap_or_else(|e| e.into_inner());
        let mut gaps = budget
            .walk_permissions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .map(|(root, folders)| {
                walk_permission_gap(
                    root,
                    names.get(root).unwrap_or(root),
                    &folders.iter().cloned().collect::<Vec<_>>(),
                )
            })
            .collect::<Vec<_>>();
        gaps.extend(
            budget
                .walk_guarded
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .iter()
                .map(|(root, folders)| {
                    walk_folder_gap(
                        root,
                        names.get(root).unwrap_or(root),
                        &folders.iter().cloned().collect::<Vec<_>>(),
                        true,
                    )
                }),
        );
        gaps
    });
    if response.success
        && (current().is_some_and(|b| b.walk_partial.load(Ordering::Acquire))
            || !permission_gaps.is_empty())
    {
        let named_gap = error.map(|error| error.message).or_else(|| {
            current().and_then(|budget| {
                budget
                    .walk_gap
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .clone()
            })
        });
        let mut gaps = Vec::new();
        if current().is_some_and(|b| b.walk_time_limit_reached.load(Ordering::Acquire)) {
            gaps.push(WALK_PARTIAL_GAP.to_string());
        }
        if let Some(gap) = named_gap {
            if gap != WALK_PARTIAL_GAP {
                gaps.push(gap);
            }
        }
        gaps.extend(permission_gaps);
        if let Some(existing) = response.data["gaps"].as_array() {
            gaps.retain(|gap| !existing.iter().any(|value| value.as_str() == Some(gap)));
        }
        if gaps.is_empty() {
            return response;
        }
        let gap = gaps.join("\n");
        response.data["complete"] = serde_json::json!(false);
        if let Some(existing) = response.data["gaps"].as_array_mut() {
            existing.extend(gaps.into_iter().map(serde_json::Value::String));
        } else {
            response.data["gaps"] = serde_json::json!(gaps);
        }
        let text = response.data["text"].as_str().unwrap_or_default();
        // Coverage details precede the shared trailer so the last line remains
        // the list's machine-readable count and narrowing advice.
        let text = match text.rsplit_once("\n\n") {
            Some((body, trailer)) if trailer.starts_with("shown ") => {
                format!("{body}\n\n{gap}\n\n{trailer}")
            }
            _ => format!("{text}\n\n{gap}"),
        };
        response.data["text"] = serde_json::json!(text);
        return response;
    }
    match error {
        Some(error) => Response::error(&response.id, error.code, error.message),
        None => response,
    }
}

test_support_visibility! {
/// A ceiling skip is a coverage gap, not a sticky I/O failure: other files
/// in the same request must still be readable.
pub(crate) fn note_large_read_skip(path: &Path) {
    note_skipped_file(path, crate::large_read_counts::WHOLE_READ_SKIP_REASON);
}
}

pub fn note_skipped_file(path: &Path, reason: &str) {
    if let Some(budget) = capture() {
        budget
            .large_read_skips
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .files
            .entry(path.to_path_buf())
            .or_default()
            .insert(reason.to_string());
    }
}

/// Keep all omission categories until the outer command has finished. Nested
/// commands and workers that inherit the budget share the collector rather
/// than adding a response field.
pub fn with_skip_disclosure(run: impl FnOnce() -> Response) -> Response {
    with_skips(false, run)
}

/// Report how many cloud-only files could not be outlined without replacing
/// the outline command's own list of skipped files.
pub fn with_cloud_disclosure(run: impl FnOnce() -> Response) -> Response {
    with_skips(true, run)
}

fn with_skips(only_when_cloud: bool, run: impl FnOnce() -> Response) -> Response {
    let _scope = enter_disclosure_if_absent();
    let budget = capture().unwrap();
    let root = {
        let mut skips = budget
            .large_read_skips
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let root = skips.is_outermost();
        *skips.depth(only_when_cloud) += 1;
        root
    };
    struct Depth(Arc<Mutex<SkipCollector>>, bool);
    impl Drop for Depth {
        fn drop(&mut self) {
            let mut skips = self.0.lock().unwrap_or_else(|e| e.into_inner());
            *skips.depth(self.1) -= 1;
        }
    }
    let depth = Depth(budget.large_read_skips, only_when_cloud);
    let mut response = run();
    drop(depth);
    if root {
        // Native search can collect skips without a request I/O deadline.
        // Publish its walk coverage before the disclosure-only budget ends.
        if budget.disclosure_only {
            response = finish_response_without_skips(response);
        }
        if only_when_cloud {
            disclose_skips(&mut response, true);
        } else {
            disclose_large_read_skips(&mut response);
        }
    }
    response
}

pub fn has_skipped_files() -> bool {
    current().is_some_and(|budget| {
        !budget
            .large_read_skips
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .files
            .is_empty()
    })
}

pub fn skip_disclosure_active() -> bool {
    capture().is_some_and(|budget| {
        budget
            .large_read_skips
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .scopes
            != 0
    })
}

test_support_visibility! {
pub(crate) fn disclose_large_read_skips(response: &mut Response) {
    disclose_skips(response, false);
}
}

fn disclose_skips(response: &mut Response, only_cloud: bool) {
    if !response.success {
        return;
    }
    let Some(budget) = capture() else { return };
    let mut skipped = budget
        .large_read_skips
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    if !skipped.is_outermost() {
        return;
    }
    if let Some(existing) = response.data["skipped_files"]
        .as_array()
        .filter(|_| !only_cloud)
    {
        for entry in existing {
            if let (Some(file), Some(reason)) = (entry["file"].as_str(), entry["reason"].as_str()) {
                let reasons = skipped.files.entry(PathBuf::from(file)).or_default();
                if let Some(all) = entry["reasons"].as_array() {
                    reasons.extend(
                        all.iter()
                            .filter_map(|reason| reason.as_str().map(str::to_string)),
                    );
                } else {
                    reasons.insert(reason.to_string());
                }
            }
        }
    }
    let SkipCollector {
        files,
        walk_permission_denials,
        ..
    } = &mut *skipped;
    for (path, reason) in walk_permission_denials {
        if let Some(reasons) = files.get_mut(path) {
            reasons.remove(reason.as_str());
            if reasons.is_empty() {
                files.remove(path);
            }
        }
    }
    if files.is_empty() && response.data.get("closed_paths_left_out").is_none() {
        return;
    }
    let total = files.len();
    let is_cloud =
        |reasons: &std::collections::BTreeSet<String>| reasons.contains(crate::cloud_files::REASON);
    let cloud_count = files.values().filter(|reasons| is_cloud(reasons)).count();
    if only_cloud && cloud_count == 0 {
        return;
    }
    let names = files.iter().filter(|(_, reasons)| is_cloud(reasons))
        .chain(files.iter().filter(|(_, reasons)| !only_cloud && !is_cloud(reasons)))
        .take(20).map(|(path, reasons)| {
        let mut entry = serde_json::json!({"file":path,"reason":reasons.iter().cloned().collect::<Vec<_>>().join("; ")});
        if reasons.len() > 1 { entry["reasons"] = serde_json::json!(reasons); }
        entry
    }).collect::<Vec<_>>();
    response.data["complete"] = serde_json::json!(false);
    if cloud_count > 0 {
        let paths: Vec<_> = names
            .iter()
            .zip(0..cloud_count)
            .map(|(entry, _)| &entry["file"])
            .collect();
        response.data["cloud_only"] = serde_json::json!({"count": cloud_count, "paths": paths});
    }
    if only_cloud {
        let text = response.data["text"].as_str().unwrap_or_default();
        let footer = response.data["structure_footer"]
            .as_str()
            .unwrap_or_default();
        let (body, footer) = text
            .strip_suffix(footer)
            .map_or((text, ""), |body| (body.trim_end(), footer));
        response.data["text"] = [body, &cloud_gap_text(cloud_count as u64), footer]
            .into_iter()
            .filter(|part| !part.is_empty())
            .collect::<Vec<_>>()
            .join("\n\n")
            .into();
        return;
    }
    response.data["skipped_files"] = serde_json::json!(names);
    response.data["skipped_files_remaining"] = serde_json::json!(total - names.len());
    let envelope = crate::list_envelope::skipped_files_envelope(names.len(), total);
    response.data["skipped_files_list_envelope"] = serde_json::json!(envelope);
    // Leave empty search text for format_search to supply "No results." and
    // notes about capped enumeration, more available rows and degraded search.
    if let Some(text) = response.data["text"]
        .as_str()
        .filter(|text| !text.is_empty())
    {
        response.data["text"] =
            serde_json::json!(append_skipped_files_text(text.to_string(), &response.data));
    }
}

pub fn append_skipped_files_text(text: String, data: &serde_json::Value) -> String {
    let gap = skipped_files_text(data);
    if gap.is_empty() {
        return text;
    }
    let text = strip_skipped_files_text(&text, data);
    match text.rsplit_once("\n\n") {
        Some((body, trailer)) if trailer.starts_with("shown ") => {
            format!("{body}\n\n{gap}\n\n{trailer}")
        }
        _ if text.is_empty() => gap,
        _ => format!("{text}\n\n{gap}"),
    }
}

pub fn strip_skipped_files_text(text: &str, data: &serde_json::Value) -> String {
    let gap = skipped_files_text(data);
    if gap.is_empty() {
        return text.to_string();
    }
    if text == gap {
        return String::new();
    }
    text.replacen(&format!("\n\n{gap}"), "", 1)
}

fn skipped_files_text(data: &serde_json::Value) -> String {
    if data.get("skipped_files_list_envelope").is_none() {
        return String::new();
    }
    let Some(files) = data["skipped_files"].as_array() else {
        return String::new();
    };
    let mut groups = std::collections::BTreeMap::<&str, Vec<&str>>::new();
    for file in files {
        if let (Some(path), Some(reason)) = (file["file"].as_str(), file["reason"].as_str()) {
            if reason != crate::cloud_files::REASON {
                groups.entry(reason).or_default().push(path);
            }
        }
    }
    let mut gap = groups
        .into_iter()
        .map(|(reason, names)| format!("{reason}\n{}", names.join("\n")))
        .collect::<Vec<_>>()
        .join("\n\n");
    if let Some(count) = data["cloud_only"]["count"].as_u64() {
        let note = cloud_gap_text(count);
        gap = if gap.is_empty() {
            note
        } else {
            format!("{note}\n\n{gap}")
        };
    }
    let closed = &data["closed_paths_left_out"];
    if let Some(count) = closed["count"].as_u64().filter(|count| *count > 0) {
        let prefix = if closed["at_least"] == true {
            "At least "
        } else {
            ""
        };
        let what = if count == 1 {
            "1 file or folder that AFT keeps closed was left out."
        } else {
            "files and folders that AFT keeps closed were left out."
        };
        let note = if count == 1 {
            format!("{prefix}{what}")
        } else {
            format!("{prefix}{count} {what}")
        };
        gap = if gap.is_empty() {
            note
        } else {
            format!("{note}\n\n{gap}")
        };
    }
    let trailer =
        crate::ndjson_text::build_ndjson_text("", data, Some("payload.skipped_files"), false);
    if !trailer.is_empty() {
        gap.push_str("\n\n");
        gap.push_str(&trailer);
    }
    gap
}

fn cloud_gap_text(count: u64) -> String {
    if count == 1 {
        "1 file is only in the cloud, so AFT didn't read it.".to_string()
    } else {
        format!("{count} files are only in the cloud, so AFT didn't read them.")
    }
}
thread_local! {
    static CURRENT: RefCell<Option<Budget>> = const { RefCell::new(None) };
    static ACTIVE_PROBE: RefCell<Option<Arc<Probe>>> = const { RefCell::new(None) };
    // Rayon shares the request's single-flight probes, but does not contend on
    // that map per file. Its workers remember successful lookups locally.
    static DIRECTORIES: RefCell<(u64, HashMap<PathBuf, Access>)> = RefCell::new((0, HashMap::new()));
    static HELPER_DEADLINE: std::cell::Cell<Option<Instant>> = const { std::cell::Cell::new(None) };
    static MUTATION_ADMISSION: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    static CARRY_FACTORY: RefCell<Option<CarryFactory>> = const { RefCell::new(None) };
    static CARRY_RESTORE: RefCell<Option<Option<CarryRestore>>> = const { RefCell::new(None) };
}

/// Higher layers carry request-local state without exposing its type to I/O.
pub(crate) type Carry = Box<dyn FnOnce() -> io::Result<Box<dyn Any + Send>> + Send>;
pub type CarryFactory = Arc<dyn Fn() -> io::Result<Carry> + Send + Sync>;
type CarryRestore = Box<dyn FnOnce() + Send>;

#[cfg(any(test, feature = "test-support"))]
static TEST_HELPER_SCOPE: std::sync::OnceLock<fn() -> Box<dyn Any>> = std::sync::OnceLock::new();

#[cfg(any(test, feature = "test-support"))]
pub fn register_test_helper_scope(scope: fn() -> Box<dyn Any>) {
    // Tool-owned counters live above this module. Their owner supplies the
    // reset scope so reused helpers start each test job with clean counters.
    let _ = TEST_HELPER_SCOPE.set(scope);
}

/// Updated alongside the higher layer's thread-local state, including restores.
/// A helper also restores state first installed by its work, even if the
/// helper was entered with no carried state at all.
pub fn replace_carry_factory(factory: Option<CarryFactory>, restore: CarryRestore) {
    CARRY_RESTORE.with(|pending| {
        if let Some(first @ None) = &mut *pending.borrow_mut() {
            *first = Some(restore);
        }
    });
    CARRY_FACTORY.with(|current| *current.borrow_mut() = factory);
}

struct CarryJobScope {
    factory: Option<CarryFactory>,
    restore: Option<Option<CarryRestore>>,
}

impl CarryJobScope {
    fn enter() -> Self {
        Self {
            factory: CARRY_FACTORY.with(|current| current.borrow().clone()),
            restore: CARRY_RESTORE.with(|pending| pending.replace(Some(None))),
        }
    }
}

impl Drop for CarryJobScope {
    fn drop(&mut self) {
        let restore = CARRY_RESTORE
            .with(|pending| pending.replace(self.restore.take()))
            .flatten();
        if let Some(restore) = restore {
            restore();
        }
        CARRY_FACTORY.with(|current| *current.borrow_mut() = self.factory.take());
    }
}

#[cfg(any(test, feature = "test-support"))]
pub fn has_carry_factory() -> bool {
    CARRY_FACTORY.with(|current| current.borrow().is_some())
}

#[cfg(any(test, feature = "test-support"))]
pub fn dirty_helper_job_state() {
    MUTATION_ADMISSION.with(|flag| flag.set(true));
    DIRECTORIES.with(|cache| {
        let mut cache = cache.borrow_mut();
        cache.0 = 42;
        cache
            .1
            .insert(PathBuf::from("old"), Access { direct: true });
    });
}

#[cfg(any(test, feature = "test-support"))]
pub fn helper_job_state() -> (bool, bool) {
    (
        DIRECTORIES.with(|cache| cache.borrow().1.is_empty()),
        MUTATION_ADMISSION.with(|flag| flag.get()),
    )
}

fn carry_refusal(path: &Path) -> io::Error {
    failure(
        path,
        "read_io_queue_timeout",
        "filesystem helper did not start before the deadline; this call did not start",
    )
}

fn capture_carry(path: &Path) -> io::Result<Option<Carry>> {
    let factory = CARRY_FACTORY.with(|current| current.borrow().clone());
    factory
        .map(|factory| {
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| factory()))
                .ok()
                .and_then(Result::ok)
                .ok_or_else(|| carry_refusal(path))
        })
        .transpose()
}

fn enter_carry(path: &Path, carry: Option<Carry>) -> io::Result<Option<Box<dyn Any + Send>>> {
    carry
        .map(|carry| {
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(carry))
                .ok()
                .and_then(Result::ok)
                .ok_or_else(|| carry_refusal(path))
        })
        .transpose()
}
pub struct Scope {
    budget: Option<Budget>,
    /// The thread's earlier workspace, when the budget brought one along.
    workspace: Option<Option<crate::cortexkit_data::AgentWorkspace>>,
    /// The same for what the thread's earlier call decided about paths.
    places: Option<Option<Arc<dyn crate::call_places::CallPlaces>>>,
}
impl Drop for Scope {
    fn drop(&mut self) {
        CURRENT.with(|current| *current.borrow_mut() = self.budget.take());
        if let Some(earlier) = self.workspace.take() {
            crate::project_content::replace_own_agent_workspace(earlier);
        }
        if let Some(earlier) = self.places.take() {
            crate::call_places::replace_current(earlier);
        }
    }
}
pub fn current() -> Option<Budget> {
    capture().filter(|budget| !budget.disclosure_only)
}

/// Carry the request's skip collector even when native search has no I/O budget.
pub fn capture() -> Option<Budget> {
    let mut budget = CURRENT.with(|current| current.borrow().clone())?;
    budget.own_workspace = crate::project_content::own_agent_workspace();
    budget.call_places = crate::call_places::current();
    Some(budget)
}

test_support_visibility! {
pub(crate) fn enter_disclosure_if_absent() -> Scope {
    enter(capture().or_else(|| Some(Budget::disclosure_only())))
}
}

/// Person approval has its own deadline; preserve the remaining filesystem and
/// reply budget when a held fetch resumes on this tool thread.
#[doc(hidden)]
pub fn exclude_secret_approval_wait(elapsed: Duration) {
    CURRENT.with(|current| {
        if let Some(budget) = current.borrow_mut().as_mut() {
            budget.deadline += elapsed;
        }
    });
}
pub fn enter_if_absent(duration: Duration) -> Scope {
    let budget = current().unwrap_or_else(|| {
        let mut budget = Budget::after(duration);
        budget.excludes_waits = true;
        budget
    });
    enter(Some(budget))
}

/// A source read should spend its default filesystem budget on the source, not
/// on loading its parser. Explicit I/O and work deadlines still apply.
pub fn with_grammar_preparation<T>(path: &Path, prepare: impl FnOnce() -> T) -> io::Result<T> {
    let started = Instant::now();
    check_grammar_preparation_deadline(path, started, started)?;
    let result = prepare();
    let finished = Instant::now();
    #[cfg(any(test, feature = "test-support"))]
    let simulated = SIMULATED_GRAMMAR_PREPARATION.with(|time| time.replace(Duration::ZERO));
    #[cfg(not(any(test, feature = "test-support")))]
    let simulated = Duration::ZERO;
    let elapsed = finished.duration_since(started) + simulated;
    give_back(elapsed);
    check_grammar_preparation_deadline(path, finished, finished + simulated)?;
    Ok(result)
}

/// Run `wait`, which reads no file of the caller, such as waiting for an index
/// that is being built. A default filesystem budget doesn't count that time, so
/// the reads after it have theirs. Whoever calls this bounds the wait itself.
pub fn outside_budget<T>(wait: impl FnOnce() -> T) -> T {
    let started = Instant::now();
    let result = wait();
    give_back(started.elapsed());
    result
}

fn give_back(elapsed: Duration) {
    CURRENT.with(|current| {
        if let Some(budget) = current.borrow_mut().as_mut() {
            if budget.excludes_waits {
                let deadline = budget.deadline + elapsed;
                budget.deadline = budget
                    .waits_until
                    .map_or(deadline, |until| deadline.min(until));
            }
        }
    });
}

#[cfg(test)]
#[test]
fn a_wait_outside_the_budget_leaves_the_reads_their_time() {
    let path = Path::new("file");
    // Long enough that a busy machine doesn't use up the budget beside the wait.
    let wait = || std::thread::sleep(Duration::from_millis(1_200));
    let after_wait = |budget: Scope| {
        outside_budget(wait);
        let checked = check_request_deadline(path, Instant::now());
        drop(budget);
        checked.is_ok()
    };
    assert!(after_wait(enter_if_absent(Duration::from_secs(1))));
    // The time limit of a caller holds for the wait, too.
    let caller = Budget::after(Duration::from_secs(1));
    assert!(!after_wait(enter(Some(caller.clone()))));
    // A service call reads within its own time, but only while its caller waits.
    let until = |after| Instant::now() + Duration::from_millis(after);
    let call = |reply| {
        enter(Some(
            Budget::after(Duration::from_secs(1)).without_waits_until(until(reply)),
        ))
    };
    assert!(after_wait(call(60_000)));
    assert!(!after_wait(call(1_100)));
    // A tighter limit inside the call holds for its waits, too.
    let capped = Budget::after(Duration::from_secs(1))
        .without_waits_until(until(60_000))
        .capped(until(1_000));
    assert!(!after_wait(enter(Some(capped))));
}

fn check_grammar_preparation_deadline(
    path: &Path,
    now: Instant,
    work_now: Instant,
) -> io::Result<()> {
    if crate::work_deadline::current().is_some_and(|deadline| work_now >= deadline) {
        return Err(content_open_timed_out(path));
    }
    check_request_deadline(path, now)
}

#[cfg(any(test, feature = "test-support"))]
thread_local! {
    static SIMULATED_GRAMMAR_PREPARATION: std::cell::Cell<Duration> = const { std::cell::Cell::new(Duration::ZERO) };
}

/// Simulate time passing inside a grammar load without making the test sleep.
#[cfg(any(test, feature = "test-support"))]
pub fn advance_grammar_preparation_for_test(elapsed: Duration) {
    SIMULATED_GRAMMAR_PREPARATION.with(|time| time.set(time.get() + elapsed));
    CURRENT.with(|current| {
        if let Some(budget) = current.borrow_mut().as_mut() {
            budget.deadline -= elapsed;
        }
    });
}
/// Scope for the path checks of a mutation the user asked for (delete, edit,
/// write, ...). A helper that has not started yet has touched nothing, and a
/// mutation has no partial answer to return, so a slow-to-schedule helper (a
/// loaded machine, or a Windows process whose thread start waits on a
/// long-running DLL load) may wait for admission until the request deadline
/// instead of the per-access cap. Once the helper starts, the usual access
/// cap applies unchanged, so a blocked filesystem still fails as
/// `read_blocked` within that cap.
pub struct MutationScope {
    previous: bool,
    _scope: Scope,
}
impl Drop for MutationScope {
    fn drop(&mut self) {
        MUTATION_ADMISSION.with(|flag| flag.set(self.previous));
    }
}
pub fn enter_mutation() -> MutationScope {
    let scope = enter_if_absent(MUTATION_BUDGET);
    MutationScope {
        previous: MUTATION_ADMISSION.with(|flag| flag.replace(true)),
        _scope: scope,
    }
}
pub fn with_budget<T>(budget: Option<Budget>, work: impl FnOnce() -> T) -> T {
    let _scope = enter(budget);
    work()
}

/// Treat a sticky I/O failure as an omitted value instead of failing the
/// request. Keep the active deadline, permission observations, and any
/// previously recorded failure.
pub fn with_optional_read<T>(work: impl FnOnce() -> T) -> Option<T> {
    if prior_failure().is_some() {
        return None;
    }
    struct Restore(Option<(Arc<Mutex<Option<Failure>>>, Arc<AtomicBool>)>);
    impl Drop for Restore {
        fn drop(&mut self) {
            if let Some((failure, failed)) = self.0.take() {
                CURRENT.with(|current| {
                    if let Some(budget) = current.borrow_mut().as_mut() {
                        budget.failure = failure;
                        budget.failed = failed;
                    }
                });
            }
        }
    }
    let failed = Arc::new(AtomicBool::new(false));
    let _restore = Restore(CURRENT.with(|current| {
        current.borrow_mut().as_mut().map(|budget| {
            (
                std::mem::take(&mut budget.failure),
                std::mem::replace(&mut budget.failed, Arc::clone(&failed)),
            )
        })
    }));
    let result = work();
    (!failed.load(Ordering::Acquire)).then_some(result)
}

/// Keep the request deadline and caches, but do not disclose the path of a
/// candidate that the caller may omit rather than return as an I/O failure.
pub fn with_private_read_diagnostics<T>(work: impl FnOnce() -> T) -> T {
    let budget = current().map(|mut budget| {
        budget.failure = Arc::default();
        budget.failed = Arc::default();
        budget.permissions = Arc::default();
        budget.walk_permissions = Arc::default();
        budget
    });
    with_budget(budget, work)
}
pub fn enter(budget: Option<Budget>) -> Scope {
    let workspace = budget
        .as_ref()
        .and_then(|budget| budget.own_workspace.clone())
        .map(|own| crate::project_content::replace_own_agent_workspace(Some(own)));
    let places = budget
        .as_ref()
        .and_then(|budget| budget.call_places.clone())
        .map(|places| crate::call_places::replace_current(Some(places)));
    Scope {
        budget: CURRENT.with(|current| current.replace(budget)),
        workspace,
        places,
    }
}
/// Keep the last `margin` of the current request's budget for its reply:
/// move the filesystem deadline `margin` earlier for the rest of the
/// command. A request calls this before its last filesystem work, so a
/// stalled read fails while the reply can still reach the caller in time.
/// Only the first call moves the deadline, so a command that reads several
/// documents keeps one margin, not one per document.
pub fn keep_reply_margin(margin: Duration) {
    CURRENT.with(|current| {
        if let Some(budget) = current.borrow_mut().as_mut() {
            if !budget.reply_margin_kept {
                budget.deadline = budget.deadline_before_reply(margin);
                budget.reply_margin_kept = true;
            }
        }
    });
}
fn deadline(at: Option<Instant>) -> Instant {
    request_deadline(at)
        .into_iter()
        .fold(Instant::now() + IO_BUDGET, Instant::min)
}

#[cfg(unix)]
pub(crate) fn content_open_deadline(at: Option<Instant>) -> Instant {
    // Give a helper time to return the file-local refusal before its owner
    // treats the filesystem call as blocked and fails the request.
    const HELPER_REPLY_MARGIN: Duration = Duration::from_millis(100);
    let end = deadline(at);
    HELPER_DEADLINE.with(|helper| {
        helper.get().map_or(end, |hard_end| {
            end.min(
                hard_end
                    .checked_sub(HELPER_REPLY_MARGIN)
                    .unwrap_or(hard_end),
            )
        })
    })
}

fn content_open_timed_out(path: &Path) -> io::Error {
    failure(
        path,
        "read_deadline_exceeded",
        "scan deadline elapsed before file access",
    )
}

fn request_deadline(at: Option<Instant>) -> Option<Instant> {
    at.into_iter()
        .chain(current().map(|budget| budget.deadline))
        .min()
}

/// Check a synchronous mutation loop without dispatching another I/O helper.
/// Record the same timeout as a bounded filesystem call so response formatting
/// returns the existing read_deadline_exceeded reply.
pub fn check_request_deadline(path: &Path, now: Instant) -> io::Result<()> {
    if let Some(error) = prior_failure() {
        return Err(error);
    }
    if request_deadline(None).is_some_and(|deadline| now >= deadline) {
        return Err(failure(
            path,
            "read_deadline_exceeded",
            "filesystem deadline elapsed before this call started",
        ));
    }
    Ok(())
}
fn failure(path: &Path, code: &'static str, reason: &str) -> io::Error {
    let message = format!("{code}: {}: {reason}", path.display());
    if let Some(budget) = current() {
        budget
            .failure
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get_or_insert_with(|| Failure {
                code,
                message: message.clone(),
            });
        budget.failed.store(true, Ordering::Release);
    }
    io::Error::new(io::ErrorKind::TimedOut, Failure { code, message })
}
fn prior_failure() -> Option<io::Error> {
    CURRENT.with(|current| {
        let current = current.borrow();
        let budget = current.as_ref()?;
        if !budget.failed.load(Ordering::Acquire) {
            return None;
        }
        let error = budget
            .failure
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .map(|failure| io::Error::new(io::ErrorKind::TimedOut, failure.clone()));
        error
    })
}

type IoJob = Box<dyn FnOnce() + Send + 'static>;

/// A published walk snapshot never holds its lock while accessing the filesystem.
/// The caller can take the last examined prefix even if the helper is stuck in `next`.
pub struct WalkProgress<T> {
    cancellation: Option<crate::executor::JobCancellation>,
    snapshot: Arc<Mutex<T>>,
    stopped: Arc<AtomicBool>,
    deadline: Instant,
    published: Arc<AtomicBool>,
}
pub struct WalkCompletion {
    pub incomplete: bool,
    pub time_limit: bool,
}

#[derive(Debug)]
struct WalkDeadlineElapsed;

impl std::fmt::Display for WalkDeadlineElapsed {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("walk deadline elapsed")
    }
}

impl std::error::Error for WalkDeadlineElapsed {}

fn walk_deadline_error() -> io::Error {
    io::Error::new(io::ErrorKind::TimedOut, WalkDeadlineElapsed)
}

#[cfg(any(test, feature = "test-support"))]
#[doc(hidden)]
pub fn walk_deadline_error_for_test() -> io::Error {
    walk_deadline_error()
}

impl<T> WalkProgress<T> {
    pub fn stopped(&self) -> bool {
        self.stopped.load(Ordering::Acquire)
            || self
                .cancellation
                .as_ref()
                .is_some_and(|token| token.cancel_requested_before_commit())
            || Instant::now() >= self.deadline
            || prior_failure().is_some()
    }
    pub fn update(&self, update: impl FnOnce(&mut T)) {
        let mut snapshot = self.snapshot.lock().unwrap_or_else(|e| e.into_inner());
        if self.stopped.load(Ordering::Acquire) {
            return;
        }
        update(&mut snapshot);
        drop(snapshot);
        self.published.store(true, Ordering::Release);
        if let Some(token) = &self.cancellation {
            token.report_progress();
        }
        ACTIVE_PROBE.with(|probe| {
            if let Some(probe) = probe.borrow().as_ref() {
                probe
                    .activity
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .progress = Some(Instant::now());
            }
        });
    }
}

pub fn run_walk<T: Clone + Send + 'static>(
    path: &Path,
    at: Option<Instant>,
    initial: T,
    work: impl FnOnce(PathBuf, WalkProgress<T>) -> io::Result<T> + Send + 'static,
) -> (T, WalkCompletion) {
    if prior_failure().is_some() || crate::network_share::withheld(path) {
        return (
            initial,
            WalkCompletion {
                incomplete: true,
                time_limit: false,
            },
        );
    }
    let deadline = request_deadline(at).unwrap_or_else(|| Instant::now() + IO_BUDGET);
    let snapshot = Arc::new(Mutex::new(initial));
    let stopped = Arc::new(AtomicBool::new(false));
    let published = Arc::new(AtomicBool::new(false));
    let progress = WalkProgress {
        cancellation: crate::executor::current_job_cancellation(),
        snapshot: snapshot.clone(),
        stopped: stopped.clone(),
        deadline,
        published: published.clone(),
    };
    let probe = Arc::new(Probe::queued(deadline));
    {
        let mut activity = probe.activity.lock().unwrap_or_else(|e| e.into_inner());
        activity.walking = true;
        activity.cancelled = Some(stopped.clone());
    }
    // A stalled descendant is a gap in this walk, not a reason to discard
    // already-discovered paths when the caller reads or admits them afterward.
    let parent = current();
    let local = parent.clone().map(|mut budget| {
        budget.failure = Arc::new(Mutex::new(None));
        budget.failed = Arc::new(AtomicBool::new(false));
        budget.walk_root = Some(path.to_path_buf());
        budget
    });
    let (result, failure) = with_budget(local, || {
        let result = run_with_timeout(
            path,
            Some(deadline),
            Arc::clone(HELPERS.get_or_init(|| Limiter::new(IO_POOL_SIZE))),
            access_budget(path),
            Some(probe),
            move |path| work(path, progress),
        );
        let failure = current()
            .and_then(|budget| {
                budget
                    .failure
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .clone()
            })
            .or_else(|| {
                result
                    .as_ref()
                    .err()
                    .and_then(|error| error.get_ref()?.downcast_ref::<Failure>().cloned())
            });
        (result, failure)
    });
    stopped.store(true, Ordering::Release);
    let failed = failure.is_some();
    let time_limit = Instant::now() >= deadline
        || result.as_ref().is_err_and(|error| {
            error
                .get_ref()
                .is_some_and(|cause| cause.is::<WalkDeadlineElapsed>())
        });
    let partial = result.is_err() || failed || time_limit;
    let named_gap = failure
        .as_ref()
        .map(|failure| failure.message.clone())
        .or_else(|| {
            result
                .as_ref()
                .err()
                .filter(|_| !time_limit)
                .map(ToString::to_string)
        });
    if partial && (published.load(Ordering::Acquire) || !failed) {
        if let Some(budget) = &parent {
            budget.walk_partial.store(true, Ordering::Release);
            if time_limit {
                budget
                    .walk_time_limit_reached
                    .store(true, Ordering::Release);
            }
            if let Some(gap) = named_gap {
                budget
                    .walk_gap
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .get_or_insert(gap);
            }
        }
    } else if let (Some(budget), Some(failure)) = (parent, failure) {
        budget
            .failure
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get_or_insert(failure);
        budget.failed.store(true, Ordering::Release);
    }
    (
        result.unwrap_or_else(|_| snapshot.lock().unwrap_or_else(|e| e.into_inner()).clone()),
        WalkCompletion {
            incomplete: partial,
            time_limit,
        },
    )
}

/// Attribute nested access to the entry being checked, not the walk's root.
pub(crate) fn reading_path(path: &Path) -> impl Drop {
    struct ReadingPath(Option<(Arc<Probe>, Option<PathBuf>)>);
    impl Drop for ReadingPath {
        fn drop(&mut self) {
            if let Some((probe, previous)) = self.0.take() {
                probe
                    .activity
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .path = previous;
            }
        }
    }
    ReadingPath(ACTIVE_PROBE.with(|probe| {
        probe.borrow().as_ref().map(|probe| {
            let previous = probe
                .activity
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .path
                .replace(path.to_path_buf());
            (probe.clone(), previous)
        })
    }))
}

#[cfg(unix)]
pub(crate) fn checking_opened_floor(path: &Path) -> impl Drop {
    struct FloorCheck(Option<(Arc<Probe>, Option<PathBuf>)>);
    impl Drop for FloorCheck {
        fn drop(&mut self) {
            if let Some((probe, previous)) = self.0.take() {
                probe
                    .activity
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .floor_check = previous;
            }
        }
    }
    FloorCheck(ACTIVE_PROBE.with(|probe| {
        probe.borrow().as_ref().map(|probe| {
            let previous = probe
                .activity
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .floor_check
                .replace(path.to_path_buf());
            (Arc::clone(probe), previous)
        })
    }))
}

pub fn walk_path(path: &Path) -> bool {
    let keep_going = ACTIVE_PROBE.with(|probe| {
        if let Some(probe) = probe.borrow().as_ref() {
            let mut activity = probe.activity.lock().unwrap_or_else(|e| e.into_inner());
            if activity
                .cancelled
                .as_ref()
                .is_some_and(|cancelled| cancelled.load(Ordering::Acquire))
            {
                return false;
            }
            activity.path = Some(path.to_path_buf());
            activity.progress = Some(Instant::now());
        }
        true
    });
    #[cfg(all(any(test, feature = "test-support"), unix))]
    stall_running_helper_if_requested(path);
    keep_going
}

pub(crate) mod walk_thread;

struct Worker {
    sender: std::sync::mpsc::Sender<IoJob>,
    retired: Arc<AtomicBool>,
}
#[derive(Default)]
struct PoolState {
    idle: Vec<Worker>,
    usable: usize,
    live: usize,
    abandoned: usize,
    spawned: u64,
    retired_total: u64,
    replacements: u64,
    queue_timeouts: u64,
    cap_hits: u64,
}
struct Limiter {
    state: Mutex<PoolState>,
    available: Condvar,
    max: usize,
    max_live: usize,
    wait_when_full: bool,
    create: std::sync::mpsc::SyncSender<()>,
    #[cfg(any(test, feature = "test-support"))]
    test_scope: Option<fn() -> Box<dyn Any>>,
    #[cfg(all(test, unix))]
    test_clock: OnceLock<Arc<regression_tests::ResultWaitClock>>,
}
impl Limiter {
    fn new(max: usize) -> Arc<Self> {
        Self::with_limits(max, MAX_IO_THREADS)
    }
    fn with_limits(max: usize, max_live: usize) -> Arc<Self> {
        Self::with_options(
            max,
            max_live,
            true,
            #[cfg(any(test, feature = "test-support"))]
            None,
        )
    }
    fn with_options(
        max: usize,
        max_live: usize,
        wait_when_full: bool,
        #[cfg(any(test, feature = "test-support"))] test_scope: Option<fn() -> Box<dyn Any>>,
    ) -> Arc<Self> {
        assert!(max > 0 && max <= max_live);
        let (create, requests) = std::sync::mpsc::sync_channel(1);
        Arc::new_cyclic(|weak: &std::sync::Weak<Self>| {
            let pool = weak.clone();
            // Creating a worker can stall, for example on Windows DLL
            // initialization. After this one-time factory startup, admission
            // callers only enqueue creation requests and wait to their deadline;
            // worker creation never holds the pool state lock.
            let _ = std::thread::Builder::new()
                .name("aft-filesystem-probe-factory".into())
                .spawn(move || {
                    while requests.recv().is_ok() {
                        let Some(pool) = pool.upgrade() else { break };
                        pool.create_worker();
                    }
                });
            Self {
                state: Mutex::new(PoolState::default()),
                available: Condvar::new(),
                max,
                max_live,
                wait_when_full,
                create,
                #[cfg(any(test, feature = "test-support"))]
                test_scope,
                #[cfg(all(test, unix))]
                test_clock: OnceLock::new(),
            }
        })
    }
    fn create_worker(self: &Arc<Self>) {
        {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if !state.idle.is_empty() || state.usable >= self.max || state.live >= self.max_live {
                return;
            }
            state.live += 1;
            state.usable += 1;
        }
        let (sender, receiver) = std::sync::mpsc::channel::<IoJob>();
        let retired = Arc::new(AtomicBool::new(false));
        let worker_retired = Arc::clone(&retired);
        let pool = Arc::downgrade(self);
        #[cfg(any(test, feature = "test-support"))]
        let test_scope = self.test_scope;
        let spawned = std::thread::Builder::new()
            .name("aft-filesystem-probe".into())
            .spawn(move || {
                let _exit = WorkerExit {
                    pool,
                    retired: worker_retired,
                };
                while let Ok(job) = receiver.recv() {
                    // A panicking job disconnects its result channel. Keep this
                    // worker alive until its caller retires it and closes sender.
                    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        let _state = HelperJobScope::enter();
                        #[cfg(any(test, feature = "test-support"))]
                        let _test_state = test_scope
                            .or_else(|| TEST_HELPER_SCOPE.get().copied())
                            .map(|scope| scope());
                        job();
                    }));
                }
            });
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if spawned.is_ok() {
            #[cfg(any(test, feature = "test-support"))]
            THREAD_SPAWNS.fetch_add(1, Ordering::Relaxed);
            state.replacements += u64::from(state.retired_total > state.replacements);
            state.spawned += 1;
            state.idle.push(Worker { sender, retired });
        } else {
            state.live -= 1;
            state.usable -= 1;
        }
        self.available.notify_all();
    }
    fn clock(&self) -> impl Fn() -> Instant + Clone + use<> {
        #[cfg(all(test, unix))]
        {
            let clock = self.test_clock.get().cloned();
            move || {
                clock
                    .as_ref()
                    .map_or_else(Instant::now, |clock| clock.now())
            }
        }
        #[cfg(not(all(test, unix)))]
        Instant::now
    }
    fn acquire(self: &Arc<Self>, at: Instant) -> Option<Permit> {
        let now = self.clock();
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let mut counted_cap = false;
        loop {
            let remaining = at.saturating_duration_since(now());
            if remaining.is_zero() {
                state.queue_timeouts += 1;
                return None;
            }
            if let Some(worker) = state.idle.pop() {
                return Some(Permit {
                    pool: Arc::clone(self),
                    worker: Some(worker),
                    reusable: true,
                });
            }
            if state.usable < self.max && state.live < self.max_live {
                if matches!(
                    self.create.try_send(()),
                    Err(std::sync::mpsc::TrySendError::Disconnected(_))
                ) {
                    return None;
                }
            }
            if state.live >= self.max_live && !counted_cap {
                state.cap_hits += 1;
                counted_cap = true;
            }
            if !self.wait_when_full && state.live >= self.max_live {
                return None;
            }
            state = self
                .available
                .wait_timeout(state, remaining)
                .unwrap_or_else(|e| e.into_inner())
                .0;
        }
    }
    fn health(&self) -> serde_json::Value {
        match self.state.try_lock() {
            Ok(state) => pool_health_snapshot(&state, self.max, self.max_live, "ready"),
            Err(error) => serde_json::json!({
                "pool_size": self.max,
                "thread_cap": self.max_live,
                "status": "unavailable",
                "reason": match error {
                    std::sync::TryLockError::WouldBlock => "state_busy",
                    std::sync::TryLockError::Poisoned(_) => "state_poisoned",
                },
            }),
        }
    }
}
struct HelperJobScope {
    _carry: CarryJobScope,
    directories: (u64, HashMap<PathBuf, Access>),
    mutation_admission: bool,
    #[cfg(any(test, feature = "test-support"))]
    canonicalize_calls: Option<Vec<PathBuf>>,
}
impl HelperJobScope {
    fn enter() -> Self {
        // Reset only at the dispatched job boundary. Nested probes run inline
        // and must keep the enclosing job's cache, counters and test hooks.
        Self {
            _carry: CarryJobScope::enter(),
            directories: DIRECTORIES.with(|cache| cache.replace(Default::default())),
            mutation_admission: MUTATION_ADMISSION.with(|flag| flag.replace(false)),
            #[cfg(any(test, feature = "test-support"))]
            canonicalize_calls: crate::path_identity::CANONICALIZE_CALLS
                .with(|calls| calls.replace(None)),
        }
    }
}
impl Drop for HelperJobScope {
    fn drop(&mut self) {
        DIRECTORIES.with(|cache| cache.replace(std::mem::take(&mut self.directories)));
        MUTATION_ADMISSION.with(|flag| flag.set(self.mutation_admission));
        #[cfg(any(test, feature = "test-support"))]
        crate::path_identity::CANONICALIZE_CALLS
            .with(|calls| *calls.borrow_mut() = self.canonicalize_calls.take());
    }
}
fn pool_health_snapshot(
    state: &PoolState,
    max: usize,
    max_live: usize,
    status: &str,
) -> serde_json::Value {
    serde_json::json!({
        "pool_size": max,
        "thread_cap": max_live,
        "status": status,
        "live": state.live,
        "idle": state.idle.len(),
        "usable": state.usable,
        "abandoned": state.abandoned,
        "spawned_total": state.spawned,
        "abandoned_total": state.retired_total,
        "replacements_total": state.replacements,
        "cap_hits_total": state.cap_hits,
        "queue_timeouts_total": state.queue_timeouts,
    })
}
pub fn helper_health() -> serde_json::Value {
    helper_health_from(&HELPERS)
}

/// Start every worker the shared filesystem helper pool keeps. The pool
/// starts workers on demand, up to its configured size, and keeps reusable
/// workers idle for later calls (only a worker abandoned after a timeout
/// exits). A test that compares this process's threads before and after some
/// work fills it first; otherwise the pool growing to meet that work reads as
/// threads the work kept.
#[cfg(any(test, feature = "test-support"))]
pub fn fill_helper_pool_for_test() {
    let pool = Arc::clone(HELPERS.get_or_init(|| Limiter::new(IO_POOL_SIZE)));
    let deadline = Instant::now() + Duration::from_secs(30);
    // Holding every permit at once leaves no idle worker to reuse, so each
    // acquire starts a new one until the pool is at its size.
    let permits: Vec<Permit> = (0..pool.max)
        .map(|_| {
            pool.acquire(deadline)
                .expect("the filesystem helper pool did not fill")
        })
        .collect();
    drop(permits);
}
fn helper_health_from(helpers: &OnceLock<Arc<Limiter>>) -> serde_json::Value {
    // Health runs on the frame loop: observing an unused pool must not start
    // its factory, and observing a busy pool must not wait for its state lock.
    match helpers.get() {
        Some(pool) => pool.health(),
        None => pool_health_snapshot(
            &PoolState::default(),
            IO_POOL_SIZE,
            MAX_IO_THREADS,
            "not_started",
        ),
    }
}
struct WorkerExit {
    pool: std::sync::Weak<Limiter>,
    retired: Arc<AtomicBool>,
}
impl Drop for WorkerExit {
    fn drop(&mut self) {
        if let Some(pool) = self.pool.upgrade() {
            let mut state = pool.state.lock().unwrap_or_else(|e| e.into_inner());
            state.live -= 1;
            if self.retired.load(Ordering::Relaxed) {
                state.abandoned -= 1;
            }
            pool.available.notify_all();
        }
    }
}
struct Permit {
    pool: Arc<Limiter>,
    worker: Option<Worker>,
    reusable: bool,
}
impl Permit {
    fn send(&mut self, job: IoJob) -> io::Result<()> {
        self.reusable = false;
        self.worker
            .as_ref()
            .unwrap()
            .sender
            .send(job)
            .map_err(|_| io::Error::other("filesystem helper stopped"))
    }
}
impl Drop for Permit {
    fn drop(&mut self) {
        let worker = self.worker.take().unwrap();
        let mut state = self.pool.state.lock().unwrap_or_else(|e| e.into_inner());
        if self.reusable {
            state.idle.push(worker);
        } else {
            // A timed-out job cannot be cancelled inside the OS. Remove its
            // healthy slot, but count its thread against the hard cap until it
            // actually exits. Closing the sender makes a late return exit.
            worker.retired.store(true, Ordering::Relaxed);
            state.usable -= 1;
            state.abandoned += 1;
            state.retired_total += 1;
        }
        self.pool.available.notify_all();
    }
}
/// Isolate boundary probes, whole walks, and reads on risky filesystems.
/// Stuck helpers retain the submitted job closure and its owned captures.
pub fn run<T: Send + 'static>(
    path: &Path,
    at: Option<Instant>,
    work: impl FnOnce(PathBuf) -> io::Result<T> + Send + 'static,
) -> io::Result<T> {
    run_with_limiter(
        path,
        at,
        Arc::clone(HELPERS.get_or_init(|| Limiter::new(IO_POOL_SIZE))),
        work,
    )
}

/// A separate helper pool whose stalled jobs cannot consume file-read workers.
#[derive(Clone)]
pub struct IsolatedPool(Arc<Limiter>);

impl IsolatedPool {
    #[cfg(any(test, feature = "test-support"))]
    pub fn with_test_scope(thread_cap: usize, scope: fn() -> Box<dyn Any>) -> Self {
        Self(Limiter::with_options(
            thread_cap,
            thread_cap,
            true,
            Some(scope),
        ))
    }
    pub fn new(thread_cap: usize) -> Self {
        Self(Limiter::with_limits(thread_cap, thread_cap))
    }

    /// Bounds optional probes without waiting behind a full pool.
    pub fn without_queue() -> Self {
        Self(Limiter::with_options(
            IO_POOL_SIZE,
            IO_POOL_SIZE,
            false,
            #[cfg(any(test, feature = "test-support"))]
            None,
        ))
    }

    /// An optional probe keeps the request deadline but leaves its failure for
    /// the caller to handle, rather than overriding the final tool response.
    pub fn run_probe<T: Send + 'static>(
        &self,
        path: &Path,
        work: impl FnOnce(PathBuf) -> io::Result<T> + Send + 'static,
    ) -> io::Result<T> {
        let budget = current().map(|mut budget| {
            budget.failure = Arc::default();
            budget.failed = Arc::default();
            budget
        });
        with_budget(budget, || self.run(path, None, work))
    }

    pub fn run<T: Send + 'static>(
        &self,
        path: &Path,
        at: Option<Instant>,
        work: impl FnOnce(PathBuf) -> io::Result<T> + Send + 'static,
    ) -> io::Result<T> {
        run_with_limiter(path, at, Arc::clone(&self.0), work)
    }
}

/// Reserves time for a bounded walk to return partial results before the bounded I/O helper's
/// deadline; a helper still stuck in one OS call remains a `read_blocked`.
pub fn deadline_before_io_timeout(
    path: &Path,
    budget: Duration,
    return_margin: Duration,
) -> Instant {
    let now = Instant::now();
    let access_deadline = now + access_budget(path);
    let hard_deadline =
        request_deadline(None).map_or(access_deadline, |request| request.min(access_deadline));
    let walk_deadline = now + budget;
    let return_deadline = hard_deadline.checked_sub(return_margin).unwrap_or(now);
    walk_deadline.min(return_deadline)
}
fn run_with_limiter<T: Send + 'static>(
    path: &Path,
    at: Option<Instant>,
    limiter: Arc<Limiter>,
    work: impl FnOnce(PathBuf) -> io::Result<T> + Send + 'static,
) -> io::Result<T> {
    // Every bounded look at a path comes through here.
    if crate::network_share::withheld(path) {
        return Err(crate::network_share::withheld_error());
    }
    run_with_timeout(path, at, limiter, access_budget(path), None, work)
}
fn access_budget(path: &Path) -> Duration {
    #[cfg(any(test, feature = "test-support"))]
    return current().map_or(IO_BUDGET, |budget| {
        budget
            .access_budget_by_path
            .get(path)
            .copied()
            .unwrap_or(budget.access_budget)
    });
    #[cfg(not(any(test, feature = "test-support")))]
    {
        let _ = path;
        IO_BUDGET
    }
}
fn run_with_timeout<T: Send + 'static>(
    path: &Path,
    at: Option<Instant>,
    limiter: Arc<Limiter>,
    access_budget: Duration,
    probe: Option<Arc<Probe>>,
    work: impl FnOnce(PathBuf) -> io::Result<T> + Send + 'static,
) -> io::Result<T> {
    #[cfg(all(test, unix))]
    let limiter = regression_tests::NEXT_CALL_LIMITER
        .take()
        .unwrap_or(limiter);
    let _reading = reading_path(path);
    if let Some(error) = prior_failure() {
        return Err(error);
    }
    let now = limiter.clock();
    let queued = now();
    let request_deadline = request_deadline(at);
    // Without a request deadline, queueing and access each get their own cap.
    // Inside a mutation, a helper may wait to be admitted and scheduled until
    // the request deadline, because nothing has run yet; see `MutationScope`.
    let queue_deadline = match request_deadline {
        Some(at) if MUTATION_ADMISSION.with(std::cell::Cell::get) => at,
        Some(at) => at.min(queued + access_budget),
        None => queued + access_budget,
    };
    if let Some(probe) = &probe {
        probe.set_deadline(queue_deadline, None);
    }
    if queued >= queue_deadline {
        return Err(failure(
            path,
            "read_deadline_exceeded",
            "filesystem deadline elapsed before this call started",
        ));
    }
    // A bounded walk already owns an isolated helper. Do not consume another
    // slot per nested directory probe (or let healthy walks deadlock each
    // other on admission). Its caller's deadline must be no later than ours.
    let walking = ACTIVE_PROBE.with(|probe| {
        probe.borrow().as_ref().is_some_and(|probe| {
            probe
                .activity
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .walking
        })
    });
    if let Some(outer) = HELPER_DEADLINE.with(|outer| {
        outer.get().filter(|outer| {
            *outer <= queue_deadline || (walking && request_deadline.is_some_and(|at| at >= *outer))
        })
    }) {
        if let Some(probe) = &probe {
            probe.set_deadline(outer, Some(now()));
        }
        return work(path.to_path_buf());
    }
    let Some(mut permit) = limiter.acquire(queue_deadline) else {
        return Err(failure(path, "read_io_queue_timeout", "no filesystem helper slot became available before the deadline; this call did not start"));
    };
    let owned = path.to_path_buf();
    let budget = current();
    // A guarded read's open checks must follow the read onto the helper.
    let checked_folder = crate::task_temp_reads::checked_folder();
    let for_itself = crate::call_places::ForItself::is_active();
    let project_work = crate::call_places::ProjectWork::of_this_thread();
    let alloc_label = crate::alloc_trace::carry();
    let carry = capture_carry(path)?;
    #[cfg(any(test, feature = "test-support"))]
    let measurements = budget.as_ref().map(|b| Arc::clone(&b.measurements));
    let (tx, rx) = std::sync::mpsc::sync_channel(1);
    let probe = probe.unwrap_or_else(|| Arc::new(Probe::queued(queue_deadline)));
    let helper_probe = Arc::clone(&probe);
    let helper_now = now.clone();
    #[cfg(any(test, feature = "test-support"))]
    if let Some(counts) = &measurements {
        counts.round_trips.fetch_add(1, Ordering::Relaxed);
    }
    permit.send(Box::new(move || {
            let _alloc_label = alloc_label.enter();
            let _checked_folder = crate::task_temp_reads::enter_checked_folder(checked_folder);
            let _for_itself = crate::call_places::ForItself::enter(for_itself);
            #[cfg(any(test, feature = "test-support"))]
            regression_tests::before_helper(&owned);
            let result = (|| {
                let _carry = enter_carry(&owned, carry)?;
                // `carry` also sets who judges opened files, but it was made
                // earlier. What applies on the caller's thread now comes last.
                let _project_work = project_work.enter();
                with_budget(budget, || {
                // Owning a slot does not mean the OS has scheduled this helper.
                // Never start expired work or blame its scheduling delay on I/O.
                // Publish the phase under the same lock used by the owner and
                // shared waiters, so neither can mistake a started access for
                // an expired queue while the helper is being scheduled.
                let mut state = helper_probe.state.lock().unwrap_or_else(|e| e.into_inner());
                let started = helper_now();
                if started >= queue_deadline {
                    return Err(failure(&owned, "read_io_queue_timeout", "filesystem helper did not start before the deadline; this call did not start"));
                }
                // Admission and scheduling are not OS access. Start the access
                // cap here, while retaining the caller's hard request deadline.
                let at = request_deadline
                    .map_or(started + access_budget, |at| at.min(started + access_budget));
                state.started = Some(started);
                state.deadline = at;
                helper_probe.ready.notify_all();
                drop(state);
                struct DeadlineScope(Option<Instant>);
                impl Drop for DeadlineScope {
                    fn drop(&mut self) {
                        HELPER_DEADLINE.with(|deadline| deadline.set(self.0));
                    }
                }
                let helper_at = if helper_probe.activity.lock().unwrap_or_else(|e| e.into_inner()).walking {
                    request_deadline.unwrap_or(at)
                } else { at };
                let _deadline = DeadlineScope(HELPER_DEADLINE.with(|deadline| deadline.replace(Some(helper_at))));
                struct ActiveProbeScope(Option<Arc<Probe>>);
                impl Drop for ActiveProbeScope {
                    fn drop(&mut self) {
                        ACTIVE_PROBE.with(|probe| *probe.borrow_mut() = self.0.take());
                    }
                }
                let _active = ActiveProbeScope(ACTIVE_PROBE.with(|probe| probe.replace(Some(helper_probe.clone()))));
                helper_probe.activity.lock().unwrap_or_else(|e| e.into_inner()).progress = Some(started);
                #[cfg(any(test, feature = "test-support"))]
                regression_tests::after_helper_start(&owned);
                work(owned)
                })
            })();
            let _ = tx.send(result);
        }))?;
    #[cfg(any(test, feature = "test-support"))]
    if let Some(counts) = &measurements {
        counts.dispatches.fetch_add(1, Ordering::Relaxed);
    }
    let mut wait_until = queue_deadline.min(queued + access_budget);
    loop {
        #[cfg(all(test, unix))]
        if let Some(clock) = limiter.test_clock.get() {
            clock.before_result_wait(wait_until);
        }
        match rx.recv_timeout(wait_until.saturating_duration_since(now())) {
            Ok(result) => {
                permit.reusable = true;
                return result;
            }
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                let state = probe.state.lock().unwrap_or_else(|e| e.into_inner());
                let Some(started) = state.started else {
                    // A mutation may wait for admission past one access cap.
                    // Look again at least once per cap, so a helper that
                    // starts late and then hangs still fails at its own
                    // access deadline instead of at the request deadline.
                    let checked_at = now();
                    if checked_at < queue_deadline {
                        wait_until = queue_deadline.min(checked_at + access_budget);
                        continue;
                    }
                    return Err(failure(
                    path,
                    "read_io_queue_timeout",
                    "filesystem helper did not start before the deadline; this call did not start",
                ));
                };
                let mut at = state.deadline;
                drop(state);
                let activity = probe.activity.lock().unwrap_or_else(|e| e.into_inner());
                let access_started = if activity.walking {
                    activity.progress.unwrap_or(started)
                } else {
                    started
                };
                let stalled_at = access_started + access_budget;
                if activity.walking {
                    at = request_deadline.map_or(stalled_at, |deadline| deadline.min(stalled_at));
                }
                let blocked_path = activity.path.clone().unwrap_or_else(|| path.to_path_buf());
                let walk_deadline = activity.walking
                    && request_deadline.is_some_and(|deadline| deadline <= stalled_at);
                if now() < at {
                    wait_until = at;
                    continue;
                }
                // A helper can miss the time reserved to send its own floor
                // refusal if it is descheduled or still waiting on the index.
                // Report that refusal without marking the request's I/O blocked.
                #[cfg(unix)]
                if let Some(path) = &activity.floor_check {
                    return Err(crate::opened_floor::refusal(path, None));
                }
                drop(activity);
                if walk_deadline {
                    return Err(walk_deadline_error());
                }
                let hint = if cfg!(target_os = "macos") {
                    "; on macOS, check ck-aft access in Privacy & Security, then retry"
                } else {
                    ""
                };
                return Err(failure(
                    &blocked_path,
                    "read_blocked",
                    &format!(
                        "OS access did not finish within {:.3} s{hint}",
                        at.saturating_duration_since(access_started).as_secs_f64()
                    ),
                ));
            }
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                return Err(io::Error::other("filesystem helper stopped"));
            }
        }
    }
}
fn directory(path: &Path, at: Option<Instant>) -> io::Result<Access> {
    directory_with_limiter(path, at, || {
        Arc::clone(HELPERS.get_or_init(|| Limiter::new(IO_POOL_SIZE)))
    })
}
fn directory_with_limiter(
    path: &Path,
    at: Option<Instant>,
    limiter: impl FnOnce() -> Arc<Limiter>,
) -> io::Result<Access> {
    let _reading = reading_path(path);
    if let Some(error) = prior_failure() {
        return Err(error);
    }
    let id = CURRENT.with(|current| current.borrow().as_ref().map(|b| b.id));
    if let Some(access) = DIRECTORIES.with(|dirs| {
        let dirs = dirs.borrow();
        (Some(dirs.0) == id)
            .then(|| dirs.1.get(path).copied())
            .flatten()
    }) {
        return Ok(access);
    }
    let budget = current().unwrap_or_else(|| Budget::after(IO_BUDGET));
    let (probe, owner) = {
        let mut dirs = budget.directories.lock().unwrap_or_else(|e| e.into_inner());
        match dirs.entry(path.to_path_buf()) {
            std::collections::hash_map::Entry::Occupied(entry) => (Arc::clone(entry.get()), false),
            std::collections::hash_map::Entry::Vacant(entry) => {
                let probe = Arc::new(Probe::queued(
                    at.map_or(budget.deadline, |at| at.min(budget.deadline)),
                ));
                entry.insert(Arc::clone(&probe));
                (probe, true)
            }
        }
    };
    let access = if owner {
        #[cfg(any(test, feature = "test-support"))]
        budget
            .measurements
            .directory_probes
            .fetch_add(1, Ordering::Relaxed);
        let result = run_with_timeout(
            path,
            at,
            limiter(),
            access_budget(path),
            Some(Arc::clone(&probe)),
            |path| {
                #[cfg(any(test, feature = "test-support"))]
                regression_tests::before_directory_probe(&path)?;
                #[cfg(all(any(test, feature = "test-support"), unix))]
                tests::before_directory_probe(&path)?;
                // Opening and advancing ReadDir probes consent, not just existence.
                let mut entries = std::fs::read_dir(&path)?;
                let _ = entries.next().transpose()?;
                let access = Access {
                    direct: local_filesystem(&path)?,
                };
                #[cfg(all(any(test, feature = "test-support"), unix))]
                tests::after_directory_probe(&path);
                Ok(access)
            },
        );
        let macos = cfg!(target_os = "macos");
        #[cfg(all(any(test, feature = "test-support"), unix))]
        let macos = macos || tests::macos_directory(path);
        observe_permission(path, &result, macos);
        let result = result.map_err(|error| ProbeError::from(&error));
        probe.state.lock().unwrap_or_else(|e| e.into_inner()).result = Some(result.clone());
        probe.ready.notify_all();
        result.map_err(|error| error.error())?
    } else {
        let request_deadline = request_deadline(at);
        #[cfg(all(test, unix))]
        let now = limiter().clock();
        #[cfg(not(all(test, unix)))]
        let now = Instant::now;
        let mut state = probe.state.lock().unwrap_or_else(|e| e.into_inner());
        while state.result.is_none() {
            // The owner may still be queued. Once it starts, all waiters follow
            // its new access deadline, without extending their own request.
            let at = request_deadline.map_or(state.deadline, |at| at.min(state.deadline));
            let remaining = at.saturating_duration_since(now());
            if remaining.is_zero() {
                let blocked = state.started.is_some() && at == state.deadline;
                return Err(failure(
                    path,
                    if blocked {
                        "read_blocked"
                    } else {
                        "read_io_queue_timeout"
                    },
                    if blocked {
                        "OS access deadline elapsed waiting for this directory's running probe"
                    } else {
                        "deadline elapsed waiting for this directory's shared probe"
                    },
                ));
            }
            state = probe
                .ready
                .wait_timeout(state, remaining)
                .unwrap_or_else(|e| e.into_inner())
                .0;
        }
        state
            .result
            .as_ref()
            .unwrap()
            .clone()
            .map_err(|error| error.error())?
    };
    DIRECTORIES.with(|dirs| {
        let mut dirs = dirs.borrow_mut();
        if dirs.0 != budget.id {
            dirs.0 = budget.id;
            dirs.1.clear();
        }
        dirs.1.insert(path.to_path_buf(), access);
    });
    Ok(access)
}
pub(crate) fn probe_directory(path: &Path, at: Option<Instant>) -> io::Result<()> {
    directory(path, at).map(|_| ())
}

/// Only descendants discovered by a read-only walk are coverage gaps. The
/// starting folder and its ancestors still require a named access error.
pub fn probe_walk_directory(root: &Path, path: &Path) -> io::Result<()> {
    let budget = current().map(|mut budget| {
        budget.walk_root = Some(root.to_path_buf());
        budget
    });
    with_budget(budget, || probe_directory(path, None))
}
fn parent(path: &Path, at: Option<Instant>) -> io::Result<Access> {
    directory(
        path.parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(Path::new(".")),
        at,
    )
}
fn cached_directory(path: &Path) -> Option<Access> {
    let id = CURRENT.with(|budget| budget.borrow().as_ref().map(|b| b.id))?;
    let local = DIRECTORIES.with(|dirs| {
        let dirs = dirs.borrow();
        (dirs.0 == id).then(|| dirs.1.get(path).copied()).flatten()
    });
    if local.is_some() {
        return local;
    }
    // Another thread of this request may already have probed the directory:
    // grep reads files on rayon workers, then stats every match again on the
    // thread that sorts the results. Reuse that finished probe, as
    // `directory` would, instead of spawning a helper per directory this
    // thread did not read itself. A probe still running is not waited for
    // here; callers then take their normal bounded path.
    let budget = current()?;
    let probe = budget
        .directories
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(path)
        .cloned()?;
    let access = match probe.state.lock().unwrap_or_else(|e| e.into_inner()).result {
        Some(Ok(access)) => access,
        _ => return None,
    };
    // Remember it on this thread too, so later files under the same
    // directory do not take the request-wide lock again.
    DIRECTORIES.with(|dirs| {
        let mut dirs = dirs.borrow_mut();
        if dirs.0 != budget.id {
            dirs.0 = budget.id;
            dirs.1.clear();
        }
        dirs.1.insert(path.to_path_buf(), access);
    });
    Some(access)
}
fn traversal_parent(path: &Path) -> Option<&Path> {
    path.parent().map(|parent| {
        if parent.as_os_str().is_empty() {
            Path::new(".")
        } else {
            parent
        }
    })
}
// A successful stat on a local filesystem permits sibling stats, not directory
// enumeration or file reads. Keep this weaker evidence out of the listing cache.
fn cached_traversal(path: &Path) -> bool {
    cached_directory(path).is_some_and(|access| access.direct)
        || CURRENT.with(|current| {
            current.borrow().as_ref().is_some_and(|budget| {
                budget
                    .traversable
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .contains(path)
            })
        })
}
fn run_traversal<T: Send + 'static>(
    path: &Path,
    at: Option<Instant>,
    work: impl FnOnce(PathBuf) -> io::Result<T> + Send + 'static,
) -> io::Result<T> {
    #[cfg(any(test, feature = "test-support"))]
    if let Some(budget) = current() {
        budget
            .measurements
            .traversal_probes
            .fetch_add(1, Ordering::Relaxed);
    }
    let (result, traversable) = run(path, at, move |path| {
        let parent = traversal_parent(&path).map(Path::to_path_buf);
        let result = work(path)?;
        // Filesystem identification can itself block, so keep it in the helper.
        let traversable = parent.filter(|parent| local_filesystem(parent).unwrap_or(false));
        Ok((result, traversable))
    })?;
    // Publish only after the caller receives success, never from a late helper.
    if let (Some(parent), Some(budget)) = (traversable, current()) {
        budget
            .traversable
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(parent);
    }
    Ok(result)
}

/// A metadata-only observation can run directly after a local traversal has
/// been checked. That observation does not authorize an open or a listing.
pub fn observe_path<T: Send + 'static>(
    path: &Path,
    at: Instant,
    observe: impl FnOnce(&Path) -> io::Result<T> + Send + 'static,
) -> io::Result<T> {
    if let Some(error) = prior_failure() {
        return Err(error);
    }
    if traversal_parent(path).is_some_and(cached_traversal) {
        if Instant::now() >= at {
            return Err(io::Error::from(io::ErrorKind::TimedOut));
        }
        observe(path)
    } else {
        run_traversal(path, Some(at), move |path| observe(&path))
    }
}
pub fn probe_target(path: &Path) -> io::Result<()> {
    if cached_directory(path).is_some() {
        return Ok(());
    }
    let metadata = if path
        .parent()
        .and_then(cached_directory)
        .is_some_and(|access| access.direct)
    {
        #[cfg(any(test, feature = "test-support"))]
        content_calls::record(content_calls::Call::PathStat);
        let metadata = std::fs::symlink_metadata(path)?;
        if metadata.file_type().is_symlink() {
            run(path, None, probe_metadata)?
        } else {
            metadata
        }
    } else {
        match run(path, None, probe_metadata) {
            Ok(metadata) => metadata,
            Err(error) => {
                if error.raw_os_error() == Some(1) {
                    let folder = permission_folder(path);
                    observe_permission(
                        &folder,
                        &Err(io::Error::from_raw_os_error(1)),
                        cfg!(target_os = "macos"),
                    );
                }
                return Err(error);
            }
        }
    };
    if metadata.is_dir() {
        directory(path, None)?;
    } else {
        parent(path, None)?;
    }
    Ok(())
}

fn probe_metadata(path: PathBuf) -> io::Result<std::fs::Metadata> {
    #[cfg(any(test, feature = "test-support"))]
    content_calls::record(content_calls::Call::PathStat);
    std::fs::metadata(path)
}
// Only positively identified local filesystems are eligible for direct reads.
// Network/FUSE/unknown mounts stay bounded per file even after a successful
// directory probe; a mount that stops responding mid-request cannot park a root.
#[cfg(any(target_os = "macos", target_os = "linux"))]
fn local_filesystem(path: &Path) -> io::Result<bool> {
    #[cfg(target_os = "macos")]
    {
        let resolved = std::fs::canonicalize(path)?;
        let text = resolved.to_string_lossy();
        // Local APFS directory access does not guarantee a cloud placeholder's
        // contents are resident. Hydration may still block on first file read.
        if text.contains("/Library/Mobile Documents/") || text.contains("/Library/CloudStorage/") {
            return Ok(false);
        }
    }
    let path = std::ffi::CString::new(path.as_os_str().as_encoded_bytes())?;
    let mut stat = std::mem::MaybeUninit::<libc::statfs>::uninit();
    if unsafe { libc::statfs(path.as_ptr(), stat.as_mut_ptr()) } != 0 {
        return Err(io::Error::last_os_error());
    }
    let stat = unsafe { stat.assume_init() };
    #[cfg(target_os = "macos")]
    {
        let name = unsafe { std::ffi::CStr::from_ptr(stat.f_mntonname.as_ptr()) };
        Ok(
            stat.f_flags & libc::MNT_LOCAL as u32 != 0
                && !name.to_bytes().starts_with(b"/Volumes/"),
        )
    }
    #[cfg(target_os = "linux")]
    {
        Ok(matches!(
            stat.f_type as u64,
            0xEF53 | 0x58465342 | 0x9123683E | 0x01021994 | 0x794c7630 | 0x2FC12FC1
        ))
    }
}
#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn local_filesystem(_: &Path) -> io::Result<bool> {
    Ok(false)
}

pub fn read(path: &Path, at: Option<Instant>) -> io::Result<Vec<u8>> {
    if Instant::now() >= deadline(at) {
        return Err(content_open_timed_out(path));
    }
    let access = parent(path, at)?;
    if !access.direct {
        return run(path, at, move |path| regular_read(&path, false, at));
    }
    let metadata = std::fs::symlink_metadata(path)?;
    if metadata.file_type().is_symlink() {
        return run(path, at, move |path| regular_read(&path, false, at));
    }
    if !metadata.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "not a regular file",
        ));
    }
    match regular_read(path, true, at) {
        #[cfg(unix)]
        Err(error) if error.raw_os_error() == Some(libc::ELOOP) => {
            run(path, at, move |path| regular_read(&path, false, at))
        }
        result => result,
    }
}

/// A regular file whose chunk reads retain the same access checks and helper
/// deadlines as a whole-file read. The descriptor stays open between chunks.
pub struct Reader {
    path: PathBuf,
    file: Option<std::fs::File>,
    direct: bool,
    at: Option<Instant>,
    /// The opened descriptor's size, taken when it was opened.
    size_at_open: u64,
}

pub fn reader(path: &Path, at: Option<Instant>) -> io::Result<Reader> {
    if Instant::now() >= deadline(at) {
        return Err(content_open_timed_out(path));
    }
    let access = parent(path, at)?;
    let metadata = access
        .direct
        .then(|| {
            #[cfg(any(test, feature = "test-support"))]
            content_calls::record(content_calls::Call::PathStat);
            std::fs::symlink_metadata(path)
        })
        .transpose()?;
    let direct = metadata
        .as_ref()
        .is_some_and(|metadata| !metadata.file_type().is_symlink());
    if direct && !metadata.as_ref().unwrap().is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "not a regular file",
        ));
    }
    let ((file, size_at_open), direct) = if direct {
        match regular_open_sized(path, true, at) {
            #[cfg(unix)]
            Err(error) if error.raw_os_error() == Some(libc::ELOOP) => (
                run(path, at, move |path| regular_open_sized(&path, false, at))?,
                false,
            ),
            result => (result?, true),
        }
    } else {
        (
            run(path, at, move |path| regular_open_sized(&path, false, at))?,
            false,
        )
    };
    Ok(Reader {
        path: path.to_path_buf(),
        file: Some(file),
        direct,
        at,
        size_at_open,
    })
}

impl Reader {
    pub fn chunk(&mut self, mut buffer: Vec<u8>, size: usize) -> io::Result<Vec<u8>> {
        if Instant::now() >= deadline(self.at) {
            return Err(failure(
                &self.path,
                "read_deadline_exceeded",
                "scan deadline elapsed during file read",
            ));
        }
        let mut file = self
            .file
            .take()
            .ok_or_else(|| io::Error::other("file read already failed"))?;
        let read = move || {
            buffer.resize(size, 0);
            let mut count = 0;
            while count < buffer.len() {
                match file.read(&mut buffer[count..]) {
                    Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                    Ok(0) => break,
                    result => count += result?,
                }
            }
            buffer.truncate(count);
            crate::io_accounting::WORK
                .content_read_bytes
                .fetch_add(count as u64, std::sync::atomic::Ordering::Relaxed);
            Ok((file, buffer))
        };
        let (file, buffer) = if self.direct {
            read()?
        } else {
            run(&self.path, self.at, move |_| read())?
        };
        self.file = Some(file);
        Ok(buffer)
    }

    /// The file's size when it was opened. A large-file read stops there, so
    /// bytes a writer appends during the read are not read.
    pub fn size_at_open(&self) -> u64 {
        self.size_at_open
    }

    /// Append at most `size` more bytes to `buffer`, reading until that many
    /// arrived or the file ended, with the same deadline and helper handling
    /// as [`Self::chunk`]. Unlike `chunk` it writes into spare capacity
    /// without zeroing it first.
    ///
    /// The buffer grows by at most `size` bytes: the reservation is exact, so
    /// it never doubles, and `read_to_end` through `take(size)` only fills
    /// the room already reserved. When that room is full it probes with a
    /// stack buffer before growing (std's `default_read_to_end`), and the
    /// probe of an exhausted `Take` reads nothing.
    pub fn append(&mut self, mut buffer: Vec<u8>, size: usize) -> io::Result<Vec<u8>> {
        if Instant::now() >= deadline(self.at) {
            return Err(failure(
                &self.path,
                "read_deadline_exceeded",
                "scan deadline elapsed during file read",
            ));
        }
        let mut file = self
            .file
            .take()
            .ok_or_else(|| io::Error::other("file read already failed"))?;
        let read = move || {
            let before = buffer.len();
            buffer.try_reserve_exact(size).map_err(io::Error::other)?;
            (&mut file).take(size as u64).read_to_end(&mut buffer)?;
            crate::io_accounting::WORK.content_read_bytes.fetch_add(
                (buffer.len() - before) as u64,
                std::sync::atomic::Ordering::Relaxed,
            );
            Ok((file, buffer))
        };
        let (file, buffer) = if self.direct {
            read()?
        } else {
            run(&self.path, self.at, move |_| read())?
        };
        self.file = Some(file);
        Ok(buffer)
    }
}

/// Open a file that AFT reads for itself, such as a manifest, without waiting
/// for a FIFO writer. Judge the opened handle so replacing an admitted path
/// cannot bypass the regular-file check.
pub fn open_content_file(path: &Path) -> io::Result<std::fs::File> {
    crate::cloud_files::require_local(path)?;
    crate::call_places::for_itself(|| open_content_file_with_observation(path, false, false))
        .map(|(file, _)| file)
}

/// Open content after a successful stat of a regular file. On Windows this
/// lets the open wait out a POSIX replacement that briefly removes the name.
#[doc(hidden)]
pub fn open_observed_content_file(path: &Path) -> io::Result<std::fs::File> {
    open_content_file_with_observation(path, false, true).map(|(file, _)| file)
}

/// Read a UTF-8 file that AFT reads for itself, like [`open_content_file`].
pub fn read_content_to_string(path: impl AsRef<Path>) -> io::Result<String> {
    std::io::read_to_string(open_content_file(path.as_ref())?)
}

/// Checked scratch and temp reads ask to open the final reparse point itself,
/// so the opened-handle check can refuse it instead of reading its target.
pub(crate) fn open_content_file_with_observation(
    path: &Path,
    no_follow: bool,
    observed_file: bool,
) -> io::Result<(std::fs::File, std::fs::Metadata)> {
    open_content_file_opened(path, no_follow, no_follow, observed_file, None)
}

/// Open a leaf observed by a directory walk, retaining the handle's metadata
/// so the caller can inspect its contents without another stat. Run this and
/// the ensuing reads together in [`run`] so a stalled open or read cannot hold
/// up the request after its filesystem deadline.
#[doc(hidden)]
pub fn open_walked_content(
    path: &Path,
    at: Option<Instant>,
) -> io::Result<(std::fs::File, std::fs::Metadata)> {
    open_content_file_opened(path, false, false, true, at)
}

/// `reparse_point` is Windows-only: open a final reparse point itself rather
/// than its target. Only checked reads ask for it; an ordinary read must keep
/// opening reparse points such as cloud placeholders through their filter.
fn open_content_file_opened(
    path: &Path,
    _no_follow: bool,
    _reparse_point: bool,
    _observed_file: bool,
    at: Option<Instant>,
) -> io::Result<(std::fs::File, std::fs::Metadata)> {
    if crate::network_share::withheld(path) {
        return Err(crate::network_share::withheld_error());
    }
    #[cfg(any(test, feature = "test-support"))]
    crate::call_places::test_hook::run(crate::call_places::test_hook::Step::Open, path);
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NONBLOCK | if _no_follow { libc::O_NOFOLLOW } else { 0 });
    }
    #[cfg(windows)]
    if _reparse_point {
        use std::os::windows::fs::OpenOptionsExt;
        options.custom_flags(windows_sys::Win32::Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT);
    }
    #[cfg(windows)]
    let file =
        crate::windows_open_retry::retry_read_open(_observed_file, request_deadline(at), || {
            #[cfg(any(test, feature = "test-support"))]
            content_calls::record(content_calls::Call::Open);
            options.open(path)
        })?;
    #[cfg(not(windows))]
    let file = {
        #[cfg(any(test, feature = "test-support"))]
        content_calls::record(content_calls::Call::Open);
        options.open(path)?
    };
    #[cfg(any(test, feature = "test-support"))]
    content_calls::record(content_calls::Call::HandleStat);
    let metadata = file.metadata()?;
    // A checked read refuses a final link with its usual refusal, the same
    // answer it gave before the link itself was opened instead of followed.
    #[cfg(windows)]
    if _reparse_point && metadata.file_type().is_symlink() {
        return Err(crate::task_temp_reads::refused());
    }
    if !metadata.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "not a regular file",
        ));
    }
    // Path floors judged the name; a hard link can give a protected file this
    // name too. Judge the opened file before the caller reads any byte.
    crate::opened_floor::check(path, &file, &metadata, at)?;
    // A folder on the way can have been replaced since the running call's
    // check, so compare where the opened file really is with what was judged.
    crate::call_places::check_opened(path, &file)?;
    Ok((file, metadata))
}

/// Open a regular file and return the opened descriptor's size.
fn regular_open_sized(
    path: &Path,
    _no_follow: bool,
    at: Option<Instant>,
) -> io::Result<(std::fs::File, u64)> {
    if !_no_follow {
        #[cfg(any(test, feature = "test-support"))]
        content_calls::record(content_calls::Call::PathStat);
        if !std::fs::metadata(path)?.is_file() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "not a regular file",
            ));
        }
    }
    #[cfg(all(any(test, feature = "test-support"), unix))]
    tests::before_regular_open(path)?;
    let scratch_check = crate::task_temp_reads::check_path(path)?;
    crate::io_accounting::WORK
        .content_reads
        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    // The direct callers already checked symlink metadata; the other callers
    // just checked the target with metadata above.
    let (file, metadata) =
        open_content_file_opened(path, _no_follow, scratch_check.is_some(), true, at)?;
    crate::task_temp_reads::check_opened(path, scratch_check.as_ref(), &file)?;
    Ok((file, metadata.len()))
}

fn regular_read(path: &Path, no_follow: bool, at: Option<Instant>) -> io::Result<Vec<u8>> {
    let (mut file, _) = regular_open_sized(path, no_follow, at)?;
    let metadata = file.metadata()?;
    let mut bytes = Vec::new();
    bytes
        .try_reserve(usize::try_from(metadata.len()).map_err(io::Error::other)?)
        .map_err(io::Error::other)?;
    file.read_to_end(&mut bytes)?;
    crate::io_accounting::WORK
        .content_read_bytes
        .fetch_add(bytes.len() as u64, std::sync::atomic::Ordering::Relaxed);
    Ok(bytes)
}
/// [`read`] a manifest or configuration file that AFT reads for itself.
pub fn read_config(path: &Path) -> io::Result<Vec<u8>> {
    crate::call_places::for_itself(|| {
        run(path, None, |path| crate::cloud_files::require_local(&path))?;
        read(path, None)
    })
}
pub fn read_to_string(path: &Path) -> io::Result<String> {
    String::from_utf8(read(path, None)?)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))
}
pub fn canonicalize(path: &Path) -> io::Result<PathBuf> {
    if let Some(error) = prior_failure() {
        return Err(error);
    }
    if cached_directory(path).is_some_and(|access| access.direct) {
        return std::fs::canonicalize(path);
    }
    // Resolving a path needs traversal, not permission to enumerate its parent.
    // Reuse a known-safe parent, otherwise isolate only canonicalize itself.
    if traversal_parent(path).is_some_and(cached_traversal)
        && std::fs::symlink_metadata(path).is_ok_and(|m| !m.file_type().is_symlink())
    {
        std::fs::canonicalize(path)
    } else {
        run_traversal(path, None, std::fs::canonicalize)
    }
}
pub fn metadata(path: &Path) -> io::Result<std::fs::Metadata> {
    if let Some(error) = prior_failure() {
        return Err(error);
    }
    // A stat must not turn into an unrelated ancestor's directory listing.
    let direct = cached_directory(path).map_or_else(
        || cached_traversal(path) || traversal_parent(path).is_some_and(cached_traversal),
        |access| access.direct,
    );
    if direct {
        let metadata = std::fs::symlink_metadata(path)?;
        if !metadata.file_type().is_symlink() {
            return Ok(metadata);
        }
    }
    run_traversal(path, None, std::fs::metadata)
}

#[cfg(any(test, feature = "test-support"))]
#[cfg_attr(not(test), allow(dead_code, unused_imports))]
#[path = "bounded_io_tests.rs"]
pub mod regression_tests;
#[cfg(all(any(test, feature = "test-support"), unix))]
pub use regression_tests::{stall_helper, stall_running_helper};
#[cfg(all(any(test, feature = "test-support"), unix))]
pub fn stall_helper_if_requested(path: &Path) {
    regression_tests::before_helper(path);
}
#[cfg(all(any(test, feature = "test-support"), unix))]
pub(crate) fn stall_running_helper_if_requested(path: &Path) {
    regression_tests::after_helper_start(path);
}

#[cfg(all(any(test, feature = "test-support"), unix))]
#[cfg_attr(not(test), allow(dead_code, unused_imports))]
pub mod tests {
    use super::*;

    #[test]
    fn carry_factory_errors_and_panics_refuse_work() {
        for phase in 0..4 {
            std::thread::spawn(move || {
                let factory: CarryFactory = Arc::new(move || match phase {
                    0 => Err(io::Error::other("injected capture failure")),
                    1 => panic!("injected capture panic"),
                    2 => Ok(Box::new(|| Err(io::Error::other("injected entry failure")))),
                    _ => Ok(Box::new(|| panic!("injected entry panic"))),
                });
                replace_carry_factory(Some(factory), Box::new(|| {}));
                let ran = Arc::new(AtomicBool::new(false));
                let called = ran.clone();
                let result = IsolatedPool::new(1).run(Path::new("carry"), None, move |_| {
                    called.store(true, Ordering::SeqCst);
                    Ok(())
                });
                assert_eq!(timeout_code(&result.unwrap_err()), "read_io_queue_timeout");
                assert!(!ran.load(Ordering::SeqCst));
                replace_carry_factory(None, Box::new(|| {}));
            })
            .join()
            .unwrap();
        }
    }
    use std::os::unix::fs::OpenOptionsExt;

    static MACOS_DIRECTORIES: LazyLock<Mutex<HashMap<PathBuf, bool>>> =
        LazyLock::new(|| Mutex::new(HashMap::new()));
    pub struct MacosProbe(PathBuf);
    impl MacosProbe {
        pub fn allow(&self) {
            MACOS_DIRECTORIES
                .lock()
                .unwrap()
                .insert(self.0.clone(), true);
        }
    }
    impl Drop for MacosProbe {
        fn drop(&mut self) {
            MACOS_DIRECTORIES.lock().unwrap().remove(&self.0);
        }
    }
    pub fn deny_macos_directory(path: &Path) -> MacosProbe {
        let path = std::fs::canonicalize(path).unwrap();
        MACOS_DIRECTORIES
            .lock()
            .unwrap()
            .insert(path.clone(), false);
        MacosProbe(path)
    }
    pub(super) fn macos_directory(path: &Path) -> bool {
        MACOS_DIRECTORIES.lock().unwrap().contains_key(path)
    }
    static BLOCKERS: LazyLock<Mutex<HashMap<PathBuf, (PathBuf, Arc<AtomicUsize>)>>> =
        LazyLock::new(|| Mutex::new(HashMap::new()));
    static PROBE_FINISHERS: LazyLock<Mutex<HashMap<PathBuf, std::sync::mpsc::Sender<()>>>> =
        LazyLock::new(|| Mutex::new(HashMap::new()));
    static FIFO_REPLACEMENTS: LazyLock<
        Mutex<HashMap<PathBuf, (Arc<AtomicUsize>, std::sync::mpsc::Sender<()>)>>,
    > = LazyLock::new(|| Mutex::new(HashMap::new()));
    pub struct BlockProbe {
        keys: Vec<PathBuf>,
        pub fired: Arc<AtomicUsize>,
        pub finished: std::sync::mpsc::Receiver<()>,
    }
    impl Drop for BlockProbe {
        fn drop(&mut self) {
            let mut blockers = BLOCKERS.lock().unwrap();
            for key in &self.keys {
                blockers.remove(key);
                PROBE_FINISHERS.lock().unwrap().remove(key);
            }
        }
    }
    pub fn block_directory_probe(directory: &Path, fifo: &Path) -> BlockProbe {
        let mut keys = vec![
            directory.to_path_buf(),
            std::fs::canonicalize(directory).unwrap(),
        ];
        keys.dedup();
        let fired = Arc::new(AtomicUsize::new(0));
        let (sender, finished) = std::sync::mpsc::channel();
        let mut blockers = BLOCKERS.lock().unwrap();
        for key in &keys {
            blockers.insert(key.clone(), (fifo.to_path_buf(), Arc::clone(&fired)));
            PROBE_FINISHERS
                .lock()
                .unwrap()
                .insert(key.clone(), sender.clone());
        }
        BlockProbe {
            keys,
            fired,
            finished,
        }
    }
    pub(super) fn after_directory_probe(path: &Path) {
        if let Some(sender) = PROBE_FINISHERS.lock().unwrap().remove(path) {
            let _ = sender.send(());
        }
    }
    pub(super) fn before_directory_probe(directory: &Path) -> io::Result<()> {
        if MACOS_DIRECTORIES.lock().unwrap().get(directory) == Some(&false) {
            return Err(io::Error::from_raw_os_error(libc::EPERM));
        }
        let blocker = BLOCKERS.lock().unwrap().get(directory).cloned();
        if let Some((path, fired)) = blocker {
            fired.fetch_add(1, Ordering::Relaxed);
            let _file = std::fs::File::open(path)?;
        }
        Ok(())
    }
    pub(super) fn before_regular_open(path: &Path) -> io::Result<()> {
        note_open(path);
        let fired = FIFO_REPLACEMENTS.lock().unwrap().remove(path);
        if let Some((fired, reached)) = fired {
            std::fs::remove_file(path)?;
            fifo(path);
            fired.fetch_add(1, Ordering::Relaxed);
            let _ = reached.send(());
        }
        Ok(())
    }
    static OPEN_WATCHES: LazyLock<Mutex<HashMap<PathBuf, Arc<AtomicUsize>>>> =
        LazyLock::new(|| Mutex::new(HashMap::new()));
    /// Counts the opens of one file's contents while it is alive, so a test
    /// can prove a file was never read.
    pub struct OpenWatch {
        path: PathBuf,
        pub opens: Arc<AtomicUsize>,
    }
    impl Drop for OpenWatch {
        fn drop(&mut self) {
            OPEN_WATCHES.lock().unwrap().remove(&self.path);
        }
    }
    pub fn watch_opens(path: &Path) -> OpenWatch {
        let opens = Arc::new(AtomicUsize::new(0));
        OPEN_WATCHES
            .lock()
            .unwrap()
            .insert(path.to_path_buf(), Arc::clone(&opens));
        OpenWatch {
            path: path.to_path_buf(),
            opens,
        }
    }
    /// Record an open of `path`'s contents for an [`OpenWatch`] on it.
    pub fn note_open(path: &Path) {
        if let Some(opens) = OPEN_WATCHES.lock().unwrap().get(path) {
            opens.fetch_add(1, Ordering::Relaxed);
        }
    }
    pub fn fifo(path: &Path) {
        let path = std::ffi::CString::new(path.as_os_str().as_encoded_bytes()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(path.as_ptr(), 0o600) }, 0);
    }
    pub fn release_fifo(path: &Path) {
        use std::io::Write;
        let mut file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(libc::O_NONBLOCK)
            .open(path)
            .unwrap();
        let _ = file.write_all(b"released\n");
    }
    #[test]
    fn blocked_open_returns_before_fifo_writer_arrives() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("blocked");
        fifo(&path);
        // A private, already-running helper: with the shared pool, a parallel
        // test or a loaded machine can make the read time out before it ever
        // reaches open(), which is a different refusal than the one under test.
        let limiter = Limiter::new(1);
        run_with_limiter(dir.path(), None, limiter.clone(), |_| Ok(())).unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        let input = path.clone();
        let thread = std::thread::spawn(move || {
            tx.send(run_with_limiter(
                &input,
                Some(Instant::now() + Duration::from_millis(300)),
                limiter,
                std::fs::read,
            ))
            .unwrap()
        });
        let before_writer = rx.recv_timeout(Duration::from_secs(5));
        release_fifo(&path);
        thread.join().unwrap();
        let error = before_writer
            .expect("read waited for a FIFO writer instead of its deadline")
            .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::TimedOut);
        assert!(error.to_string().contains("read_blocked"));
    }
    #[test]
    fn sequential_probes_reuse_helper_threads() {
        let limiter = Limiter::new(4);
        let budget = Budget::after(Duration::from_secs(5));
        let mut threads = HashSet::new();
        with_budget(Some(budget.clone()), || {
            for _ in 0..40 {
                threads.insert(
                    run_with_limiter(Path::new("healthy"), None, limiter.clone(), |_| {
                        Ok(std::thread::current().id())
                    })
                    .unwrap(),
                );
            }
        });
        assert!(
            threads.len() <= 4,
            "spawned {} helpers for 40 sequential probes",
            threads.len()
        );
    }

    #[test]
    fn timed_out_helper_is_replaced_without_delaying_later_probes() {
        let limiter = Limiter::new(1);
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let (started_tx, started_rx) = std::sync::mpsc::channel();
        let first_pool = limiter.clone();
        let first = std::thread::spawn(move || {
            // The deadline also covers the helper's start. On a loaded runner a
            // 150 ms deadline can pass before the helper runs the closure, which
            // drops `started_tx` and fails the test without a blocked read.
            run_with_limiter(
                Path::new("blocked"),
                Some(Instant::now() + Duration::from_secs(3)),
                first_pool,
                move |_| {
                    started_tx.send(()).unwrap();
                    release_rx.recv().unwrap();
                    Ok(())
                },
            )
        });
        started_rx.recv_timeout(Duration::from_secs(30)).unwrap();
        let blocked = first.join().unwrap().unwrap_err();
        let before = Instant::now();
        let later = run_with_limiter(
            Path::new("healthy"),
            Some(before + Duration::from_millis(150)),
            limiter.clone(),
            |_| Ok(42),
        );
        let health = limiter.health();
        release_tx.send(()).unwrap();
        assert_eq!(timeout_code(&blocked), "read_blocked");
        assert_eq!(
            later.unwrap(),
            42,
            "a timed-out helper must not retain the healthy slot"
        );
        assert!(before.elapsed() < Duration::from_millis(300));
        assert_eq!(health["abandoned"], 1);
        assert_eq!(health["replacements_total"], 1);
        assert_eq!(health["spawned_total"], 2);
    }

    #[test]
    fn abandoned_helper_cap_bounds_threads_and_recovers_after_release() {
        let pool = Limiter::with_limits(1, 2);
        let watchdog = Duration::from_secs(30);
        let access_cap = Duration::from_millis(80);
        let mut releases = Vec::new();
        for _ in 0..2 {
            let (release, blocked) = std::sync::mpsc::channel();
            let (started, running) = std::sync::mpsc::channel();
            releases.push(release);
            let budget = Budget::after(watchdog).with_access_budget(access_cap);
            let error = with_budget(Some(budget), || {
                // Give admission its own watchdog so starting a helper does
                // not have to fit within the short access cap.
                let _admission = enter_mutation();
                run_with_limiter(Path::new("blocked"), None, pool.clone(), move |_| {
                    started.send(()).unwrap();
                    let _ = blocked.recv();
                    Ok(())
                })
            })
            .unwrap_err();
            assert_eq!(timeout_code(&error), "read_blocked", "{error}");
            running
                .recv_timeout(watchdog)
                .expect("the abandoned helper must have entered the blocking job");
        }
        let fired = Arc::new(AtomicBool::new(false));
        let work_fired = fired.clone();
        let queued_pool = pool.clone();
        let (result, returned) = std::sync::mpsc::channel();
        let caller = std::thread::spawn(move || {
            let _ = result.send(run_with_timeout(
                Path::new("queued"),
                None,
                queued_pool,
                access_cap,
                None,
                move |_| {
                    work_fired.store(true, Ordering::Relaxed);
                    Ok(())
                },
            ));
        });
        let error = returned
            .recv_timeout(watchdog)
            .expect("the queued call must time out before either helper is released")
            .unwrap_err();
        caller.join().unwrap();
        let health = {
            // Take an exact snapshot even if the factory briefly holds the lock.
            let state = pool.state.lock().unwrap();
            pool_health_snapshot(&state, pool.max, pool.max_live, "ready")
        };
        for release in releases {
            release.send(()).unwrap();
        }
        assert_eq!(timeout_code(&error), "read_io_queue_timeout");
        assert!(!fired.load(Ordering::Relaxed));
        assert_eq!(health["live"], 2);
        assert_eq!(health["abandoned"], 2);
        assert_eq!(health["spawned_total"], 2);
        assert_eq!(health["replacements_total"], 1);
        assert_eq!(health["cap_hits_total"], 1);
        assert_eq!(health["queue_timeouts_total"], 1);
        run_with_timeout(Path::new("recovered"), None, pool, watchdog, None, |_| {
            Ok(())
        })
        .unwrap();
    }

    #[test]
    fn reused_helper_resets_deadline_and_request_context() {
        let pool = Limiter::new(1);
        let first = Budget::after(IO_BUDGET);
        let first_id = first.id;
        with_budget(Some(first), || {
            run_with_limiter(Path::new("first"), None, pool.clone(), move |_| {
                assert_eq!(current().unwrap().id, first_id);
                assert!(HELPER_DEADLINE.with(|at| at.get()).is_some());
                Ok(())
            })
        })
        .unwrap();
        let mut permit = pool.acquire(Instant::now() + IO_BUDGET).unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        permit
            .send(Box::new(move || {
                tx.send((
                    current().is_none(),
                    HELPER_DEADLINE.with(|at| at.get()).is_none(),
                ))
                .unwrap();
            }))
            .unwrap();
        let (request_cleared, deadline_cleared) = rx.recv_timeout(IO_BUDGET).unwrap();
        permit.reusable = true;
        assert!(
            request_cleared,
            "a reused helper retained the previous request"
        );
        assert!(
            deadline_cleared,
            "a reused helper retained the previous deadline"
        );
    }

    #[test]
    fn saturation_waits_for_a_healthy_helper_instead_of_claiming_blocked_access() {
        let limiter = Limiter::new(1);
        let (started_tx, started_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let first_limiter = Arc::clone(&limiter);
        let first = std::thread::spawn(move || {
            run_with_limiter(Path::new("first"), None, first_limiter, move |_| {
                started_tx.send(()).unwrap();
                release_rx.recv().unwrap();
                Ok(1)
            })
        });
        started_rx.recv_timeout(Duration::from_secs(30)).unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        let second = std::thread::spawn(move || {
            tx.send(run_with_limiter(Path::new("second"), None, limiter, |_| {
                Ok(2)
            }))
            .unwrap()
        });
        assert!(rx.recv_timeout(Duration::from_millis(30)).is_err());
        release_tx.send(()).unwrap();
        assert_eq!(first.join().unwrap().unwrap(), 1);
        assert_eq!(
            rx.recv_timeout(Duration::from_secs(30)).unwrap().unwrap(),
            2
        );
        second.join().unwrap();
    }
    #[test]
    fn saturation_deadline_is_queue_timeout_not_read_blocked() {
        let limiter = Limiter::new(1);
        let permit = limiter
            .acquire(Instant::now() + Duration::from_secs(1))
            .unwrap();
        let fired = Arc::new(AtomicUsize::new(0));
        let work_fired = Arc::clone(&fired);
        let budget = Budget::after(Duration::from_millis(80));
        let error = with_budget(Some(budget.clone()), || {
            run_with_limiter(Path::new("queued"), None, limiter, move |_| {
                work_fired.fetch_add(1, Ordering::Relaxed);
                Ok(())
            })
        })
        .unwrap_err();
        drop(permit);
        assert!(error.to_string().contains("read_io_queue_timeout"));
        assert!(!error.to_string().contains("read_blocked"));
        assert_eq!(fired.load(Ordering::Relaxed), 0);
        assert_eq!(
            budget.failure.lock().unwrap().as_ref().unwrap().code,
            "read_io_queue_timeout"
        );
    }
    #[test]
    fn accessible_directory_never_opens_a_fifo_as_a_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("fifo");
        fifo(&path);
        let error = with_budget(Some(Budget::after(IO_BUDGET)), || read(&path, None)).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
    }
    #[test]
    fn fifo_replacement_after_admission_cannot_block_direct_open() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("regular.txt");
        std::fs::write(&path, "regular\n").unwrap();
        let fired = Arc::new(AtomicUsize::new(0));
        let (reached_tx, reached_rx) = std::sync::mpsc::channel();
        FIFO_REPLACEMENTS
            .lock()
            .unwrap()
            .insert(path.clone(), (Arc::clone(&fired), reached_tx));
        let input = path.clone();
        let (tx, rx) = std::sync::mpsc::channel();
        let thread = std::thread::spawn(move || tx.send(read(&input, None)).unwrap());
        let reached = reached_rx.recv_timeout(IO_BUDGET + Duration::from_secs(1));
        let before_writer = rx.recv_timeout(Duration::from_secs(30));
        if fired.load(Ordering::Relaxed) > 0 {
            release_fifo(&path);
        }
        thread.join().unwrap();
        reached.expect("the replacement must happen after file admission");
        let error = before_writer
            .expect("a FIFO replacement blocked the direct open")
            .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
        assert_eq!(fired.load(Ordering::Relaxed), 1);
    }
}

#[cfg(all(test, unix))]
mod modes_macos_tests {
    use super::*;

    /// Set for a run of this test program from an app folder.
    const LISTED_NAME: &str = "AFT_TEST_LISTED_NAME";

    /// System Settings lists an app under its own name, which the refusal must say.
    #[cfg(target_os = "macos")]
    #[test]
    fn macos_permission_refusal_names_the_app_that_aft_runs_from() {
        use crate::pinned_executable::app_fixture::{build_app_fixture, APP_FIXTURE_PROGRAM};
        let deploy = tempfile::tempdir().unwrap();
        let app = build_app_fixture(&std::env::current_exe().unwrap(), deploy.path(), "1");
        // An installed app is started through a link outside it.
        let link = deploy.path().join("ck-aft");
        std::os::unix::fs::symlink(app.join(APP_FIXTURE_PROGRAM), &link).unwrap();
        let output = std::process::Command::new(link)
            .args(["--exact", "bounded_io::modes_macos_tests::macos_permission_observation_preserves_eperm_and_named_folder"])
            .env(LISTED_NAME, "Code Tools")
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        assert!(String::from_utf8_lossy(&output.stdout).contains("1 passed"));
    }

    #[test]
    fn macos_permission_observation_preserves_eperm_and_named_folder() {
        let dir = tempfile::tempdir().unwrap();
        let budget = Budget::after(IO_BUDGET);
        let _scope = enter(Some(budget.clone()));
        let error = ProbeError::from(&io::Error::from_raw_os_error(libc::EPERM));
        assert_eq!(error.error().raw_os_error(), Some(libc::EPERM));
        observe_permission(dir.path(), &Err(error.error()), true);
        let response = finish_response(Response::success("probe", serde_json::json!({})));
        assert_eq!(response.data["code"], "macos_permission_denied");
        assert_eq!(response.data["folder"], serde_json::json!(dir.path()));
        let program = std::env::var(LISTED_NAME).unwrap_or_else(|_| "ck-aft".into());
        assert_eq!(response.data["program"], program);
        let grant =
            format!("; grant {program} access in System Settings → Privacy & Security, then retry");
        let message = response.data["message"].as_str().unwrap();
        assert!(message.ends_with(&grant), "{message}");
        assert_eq!(budget.permissions().len(), 1);
        #[cfg(target_os = "macos")]
        {
            // This records its own observation, so it comes after the count.
            let refused = access_error("probe", dir.path(), error.error());
            assert_eq!(refused.data["program"], program);
            let message = refused.data["message"].as_str().unwrap();
            assert!(message.ends_with(&grant), "{message}");
        }
        let non_macos = Budget::after(IO_BUDGET);
        let _scope = enter(Some(non_macos.clone()));
        observe_permission(dir.path(), &Err(error.error()), false);
        assert!(non_macos.permissions().is_empty());
    }
}

#[cfg(test)]
mod probe_target_tests {
    use super::*;

    #[test]
    fn windows_invalid_glob_name_probes_ancestors_but_access_denial_does_not() {
        let invalid_name = io::Error::from_raw_os_error(123);
        let glob = Path::new(r"C:\project\*.txt");
        assert!(missing_probe_target(&invalid_name, glob, true));
        assert!(!missing_probe_target(&invalid_name, glob, false));
        assert!(!missing_probe_target(
            &invalid_name,
            Path::new(r"C:\project\file.txt"),
            true
        ));
        assert!(!missing_probe_target(
            &io::Error::from_raw_os_error(5),
            glob,
            true
        ));
        assert!(missing_probe_target(
            &io::Error::new(io::ErrorKind::NotFound, "missing"),
            glob,
            true
        ));
    }
}
