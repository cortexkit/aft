//! Live reload of AFT config file edits.
//!
//! A bound root normally reads `~/.config/cortexkit/aft.jsonc` and
//! `<root>/.cortexkit/aft.jsonc` only when a session connects (configure).
//! This module applies an edit to either file while the root stays bound, but
//! only for the keys that are safe to change under running sessions: the ones
//! read from a fresh config snapshot on every call, plus a few that need one
//! existing setter pushed. Every other changed key is logged as deferred and
//! is applied by the next configure, exactly as before.
//!
//! The reload never runs `handle_configure`. It re-resolves both files with the
//! same resolver and trust boundary, copies only the live keys onto the
//! published snapshot and publishes that with a compare-and-swap. It runs on a
//! maintenance lane that holds the root's read gate, so it never waits for
//! in-flight requests; each request keeps the snapshot it pinned when it was
//! admitted (`AppContext::pin_config`).
//!
//! The design is in `docs/design/config-live-reload.md`.

use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{mpsc, Arc};
use std::thread;
use std::time::{Duration, Instant};

pub(crate) mod history_runtime;
mod local_history;
pub mod schema;
mod watch_sync;

pub use watch_sync::start_post_ack_config_watches;

use crate::watcher_filter::config_events::is_config_file_name;
pub use crate::watcher_filter::config_events::{
    is_project_config_event_path, ConfigReloadSignal, CONFIG_RELOAD_DEBOUNCE,
};

use crate::config::{Config, SandboxWorkerEscapeRoute};
use crate::config_resolve::{
    resolve_config_onto_with_diagnostics_for_mode, ConfigMode, ConfigTier,
};
pub use crate::config_sources::{set_process_user_config_path, ConfigSources, TierSource};
use crate::context::AppContext;
use crate::sandbox_spawn::effective_profile_mode;

/// File name both config tiers use.
const CONFIG_FILE_NAME: &str = "aft.jsonc";

/// Largest config file a live reload accepts, the same bound the bind-time
/// read applies. An oversized or invalid file is reported instead of applied.
const CONFIG_READ_LIMIT: usize = 1024 * 1024;

/// `<root>/.cortexkit/aft.jsonc`.
pub fn project_config_path(project_root: &Path) -> PathBuf {
    project_root.join(".cortexkit").join(CONFIG_FILE_NAME)
}

thread_local! {
    static STAGED_SOURCES: RefCell<Option<ConfigSources>> = const { RefCell::new(None) };
}

/// Called by configure once its candidate resolved. The sources become the
/// root's record only if configure then succeeds ([`finish_configure`]).
pub fn stage_configure_sources(sources: ConfigSources) {
    STAGED_SOURCES.with(|staged| *staged.borrow_mut() = Some(sources));
}

#[doc(hidden)]
pub struct ConfigureSourcesScope;

#[doc(hidden)]
pub fn configure_sources_scope() -> ConfigureSourcesScope {
    STAGED_SOURCES.with(|staged| staged.borrow_mut().take());
    ConfigureSourcesScope
}

impl Drop for ConfigureSourcesScope {
    fn drop(&mut self) {
        STAGED_SOURCES.with(|staged| staged.borrow_mut().take());
    }
}

/// Called when configure returns. A successful configure applied everything
/// in the files, so its sources replace the record and any pending reload for
/// that content is moot. A failed one leaves the record as it was.
pub fn finish_configure(ctx: &AppContext, success: bool) {
    let Some(sources) = STAGED_SOURCES.with(|staged| staged.borrow_mut().take()) else {
        return;
    };
    if !success {
        return;
    }
    ctx.begin_configure_ack_step("config_sources_commit");
    {
        let _reload = ctx.config_live().reload_lock.lock();
        let config = ctx.config();
        let prepared = crate::subc_config::current_prepared_bind_config();
        let observation = if let Some(prepared) = prepared.as_ref() {
            prepared
                .history_user()
                .map(history_runtime::Observation::prepared)
        } else if let Some(source) = &sources.approved_user {
            Some(history_runtime::Observation::approved(
                source,
                source.user_snapshot_with_provenance(),
            ))
        } else {
            history_runtime::Observation::standalone(
                &sources.user,
                ctx.app().subc_connection_file().is_some(),
            )
        };
        let runtime = ctx.bind_history_runtime(&storage_of(&config));
        if let Some(Err(error)) = finish_history_commit(ctx, &runtime, || {
            ctx.while_config_current(&config, || runtime.commit(observation, true))
        }) {
            tracing::warn!(error = %error, "could not commit local history at bind");
        }
        ctx.history_for(config.harness.as_ref(), false);
        let snapshot_id = sources.prepared_bind_snapshot_id.unwrap_or(0);
        {
            let state = ctx.config_live();
            *state.sources.lock() = Some(sources);
            state
                .personal_config_revision
                .fetch_add(1, Ordering::Release);
        }
        ctx.config_live()
            .applied_bind_snapshot
            .store(snapshot_id, Ordering::Release);
        // A connect resolves the files afresh; nothing it applied is held.
        ctx.config_live()
            .project_hold_active
            .store(false, Ordering::Release);
    }
    if crate::semantic_admission::daemon_bind_scope().is_some() {
        // The daemon schedules reconciliation only after writing the bind ack.
        ctx.config_live()
            .daemon_watches
            .get_or_init(Default::default);
    } else {
        ctx.begin_configure_ack_step("config_watches");
        sync_config_watches(ctx);
    }
}

fn storage_of(config: &Config) -> PathBuf {
    crate::storage_path::storage_dir(config.storage_dir.as_deref())
}

fn finish_history_commit<R>(
    ctx: &AppContext,
    runtime: &Arc<history_runtime::StorageHistory>,
    commit: impl FnOnce() -> R,
) -> R {
    let before = runtime.is_off();
    let result = commit();
    if !before && runtime.is_off() {
        ctx.schedule_history_cache_release();
        release_actor_history_caches(&ctx.app(), runtime, Some(ctx));
    }
    result
}

fn release_actor_history_caches(
    app: &crate::context::App,
    runtime: &Arc<history_runtime::StorageHistory>,
    except: Option<&AppContext>,
) {
    if let Some(contexts) = app.try_memory_contexts() {
        for (_, actor) in contexts {
            if except.is_none_or(|ctx| !std::ptr::eq(actor.as_ref(), ctx))
                && actor
                    .config_live()
                    .history
                    .read()
                    .as_ref()
                    .is_some_and(|other| Arc::ptr_eq(other, runtime))
            {
                actor.schedule_history_cache_release();
            }
        }
    }
}

/// Observe the user file in standalone or when the daemon does not serve settings.
pub fn reload_file_history(ctx: &AppContext, user_path: Option<PathBuf>) {
    let _reload = ctx.config_live().reload_lock.lock();
    let tier = TierSource {
        tier: "user",
        path: user_path,
        text: None,
        from_file: true,
    };
    let source = match read_tier(&tier) {
        TierRead::Use(tier) => history_runtime::Observation::standalone(
            &tier,
            ctx.app().subc_connection_file().is_some(),
        ),
        TierRead::Error(_) => None,
    };
    if let Err(error) = commit_history(ctx, source) {
        tracing::warn!(error = %error, "could not commit local history from the user file");
    }
}

/// Called once per approved user update, including when there are no project actors.
pub fn commit_daemon_history(
    ctx: &AppContext,
    user: &crate::subc_config::ApprovedUser,
    pending: bool,
) -> std::io::Result<()> {
    let _reload = ctx.config_live().reload_lock.lock();
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    aft_shell::sandbox_spawn::sign_in_floor::publish_user_roles(
        (!pending)
            .then(|| {
                user.user_snapshot_with_provenance()
                    .all_shell_roles_confined()
            })
            .flatten(),
    );
    commit_history(ctx, Some(daemon_history_observation(user, pending)))
}

pub fn replace_daemon_history(
    ctx: &AppContext,
    user: &crate::subc_config::ApprovedUser,
    tier: ConfigTier,
    provenance: crate::subc_config::UserViewProvenance,
    pending: bool,
) -> std::io::Result<()> {
    let _reload = ctx.config_live().reload_lock.lock();
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    let confinement = (!pending)
        .then(|| {
            crate::subc_config::ApprovedUserSnapshot {
                tier: tier.clone(),
                revision: 0,
                provenance,
            }
            .all_shell_roles_confined()
        })
        .flatten();
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    if confinement != Some(true) {
        aft_shell::sandbox_spawn::sign_in_floor::publish_user_roles(confinement);
    }
    user.replace_with_provenance(tier, provenance);
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    if confinement == Some(true) {
        aft_shell::sandbox_spawn::sign_in_floor::publish_user_roles(confinement);
    }
    commit_history(ctx, Some(daemon_history_observation(user, pending)))
}

fn daemon_history_observation(
    user: &crate::subc_config::ApprovedUser,
    pending: bool,
) -> history_runtime::Observation {
    let source = history_runtime::Observation::approved(user, user.user_snapshot_with_provenance());
    if pending {
        source.pending()
    } else {
        source
    }
}

/// A refused view is still the exact user document for purposes of stopping
/// history. It is not installed as the effective settings of a project.
pub fn commit_rejected_daemon_history(
    ctx: &AppContext,
    user: &crate::subc_config::ApprovedUser,
    rejected: crate::subc_config::ApprovedUserSnapshot,
) -> std::io::Result<()> {
    let _reload = ctx.config_live().reload_lock.lock();
    commit_history(
        ctx,
        Some(history_runtime::Observation::approved(user, rejected).rejected()),
    )
}

fn commit_history(
    ctx: &AppContext,
    source: Option<history_runtime::Observation>,
) -> std::io::Result<()> {
    let runtime = ctx.bind_history_runtime(&storage_of(&ctx.config_unpinned()));
    finish_history_commit(ctx, &runtime, || runtime.commit(source, false))
}

/// Keep the bind refusal intact, but apply the switch from the exact observation
/// that was refused rather than re-reading the file on the error path.
pub fn observe_rejected_history_bind(
    app: &crate::context::App,
    storage: &Path,
    error: &crate::subc_config::ConfigObservationError,
) {
    let Some(user) = error.history_user().filter(|(source, _)| source.is_none()) else {
        return;
    };
    let runtime = app.history_roots().at(storage);
    let was_off = runtime.is_off();
    if let Err(error) = runtime.commit(
        Some(history_runtime::Observation::prepared(user).rejected()),
        false,
    ) {
        tracing::warn!(error = %error, "could not commit local history for a refused bind");
    }
    if !was_off && runtime.is_off() {
        release_actor_history_caches(app, &runtime, None);
    }
}

pub fn observe_rejected_standalone_history(ctx: &AppContext, sources: &ConfigSources) {
    if sources.approved_user.is_some() {
        return;
    }
    let _reload = ctx.config_live().reload_lock.lock();
    if let Err(error) = commit_history(
        ctx,
        history_runtime::Observation::standalone(&sources.user, false)
            .map(history_runtime::Observation::rejected),
    ) {
        tracing::warn!(error = %error, "could not commit local history for a refused bind");
    }
}

fn commit_rejected_history(
    ctx: &AppContext,
    config: &Arc<Config>,
    source: Option<history_runtime::Observation>,
) {
    let runtime = ctx.bind_history_runtime(&storage_of(config));
    if let Some(Err(error)) = finish_history_commit(ctx, &runtime, || {
        ctx.while_config_current(config, || {
            runtime.commit(source.map(history_runtime::Observation::rejected), false)
        })
    }) {
        tracing::warn!(error = %error, "could not commit local history for a rejected reload");
    }
}

/// Per-root live reload state, owned by the root's `AppContext`.
#[derive(Default)]
pub struct ConfigLiveState {
    personal_config_revision: AtomicU64,
    personal_configs:
        parking_lot::Mutex<std::collections::HashMap<String, personal_routes::Snapshot>>,
    applied_bind_snapshot: AtomicU64,
    signal: Arc<ConfigReloadSignal>,
    sources: Arc<parking_lot::Mutex<Option<ConfigSources>>>,
    watches: parking_lot::Mutex<ContextWatches>,
    daemon_watches: std::sync::OnceLock<watch_sync::DaemonWatchSync>,
    /// Whether the running project watcher covers `<root>/.cortexkit/`.
    project_watcher_sees_config: AtomicBool,
    /// The last reload error logged, so a file that stays broken is reported once.
    last_error: parking_lot::Mutex<Option<String>>,
    /// The last reload report, for tests and status.
    last_outcome: parking_lot::Mutex<Option<ReloadOutcome>>,
    /// Whether a project loosening is being held. While it is, the published
    /// security values are part of the floor, because they may include
    /// hardening from project texts that were never recorded (a later project
    /// edit made while an earlier one was held). Cleared by a connect.
    project_hold_active: AtomicBool,
    /// Serializes a reload's read-resolve-publish-record sequence with
    /// configure's recording of what it applied, so a reload in flight cannot
    /// set `project_hold_active` after a configure cleared it.
    reload_lock: parking_lot::Mutex<()>,
    history: parking_lot::RwLock<Option<Arc<history_runtime::StorageHistory>>>,
    history_cache_release_pending: AtomicBool,
    bind_config_revision: AtomicU64,
}

#[derive(Default)]
struct ContextWatches {
    user: Option<ConfigFileWatch>,
    project_fallback: Option<ConfigFileWatch>,
}

impl ConfigLiveState {
    pub(crate) fn note_full_config_publication(&self) {
        self.bind_config_revision.fetch_add(1, Ordering::Release);
    }

    #[doc(hidden)]
    pub fn applied_bind_snapshot(&self) -> Option<u64> {
        match self.applied_bind_snapshot.load(Ordering::Acquire) {
            0 => None,
            id => Some(id),
        }
    }

    #[doc(hidden)]
    pub fn clear_applied_bind_snapshot(&self) {
        self.applied_bind_snapshot.store(0, Ordering::Release);
    }
    pub fn signal(&self) -> Arc<ConfigReloadSignal> {
        Arc::clone(&self.signal)
    }

    /// Whether a reload is due now (debounce elapsed).
    pub fn reload_due(&self) -> bool {
        self.signal.is_due()
    }

    #[doc(hidden)]
    pub fn project_config_attach_check(&self) -> Option<impl FnOnce() + Send + 'static> {
        self.daemon_watches.get().map(|_| self.attach_check(true))
    }

    fn attach_check(&self, project: bool) -> impl FnOnce() + Send + 'static {
        let sources = Arc::clone(&self.sources);
        let signal = self.signal();
        move || {
            let tier = sources.lock().as_ref().map(|sources| {
                if project {
                    sources.project.clone()
                } else {
                    sources.user.clone()
                }
            });
            if let Some(tier) = tier {
                check_config_tier(&tier, &signal);
            }
        }
    }

    pub fn sources(&self) -> Option<ConfigSources> {
        self.sources.lock().clone()
    }

    #[doc(hidden)]
    pub fn daemon_managed(&self) -> bool {
        self.sources
            .lock()
            .as_ref()
            .is_some_and(|sources| sources.approved_user.is_some())
    }

    pub fn last_outcome(&self) -> Option<ReloadOutcome> {
        self.last_outcome.lock().clone()
    }

    pub fn set_project_watcher_sees_config(&self, sees: bool) {
        self.project_watcher_sees_config
            .store(sees, Ordering::Release);
    }

    pub fn has_project_fallback_watch(&self) -> bool {
        self.watches.lock().project_fallback.is_some()
    }

    pub fn has_user_watch(&self) -> bool {
        self.watches.lock().user.is_some()
    }

    /// Remove the root's own config file watches. Each stops when the
    /// returned handle drops; the next [`sync_config_watches`] restarts the
    /// ones the root's state still calls for.
    pub(crate) fn take_watches(&self) -> Vec<ConfigFileWatch> {
        let mut watches = self.watches.lock();
        [watches.user.take(), watches.project_fallback.take()]
            .into_iter()
            .flatten()
            .collect()
    }

    #[cfg(feature = "test-support")]
    pub(crate) fn project_fallback_file_for_test(&self) -> Option<PathBuf> {
        self.watches
            .lock()
            .project_fallback
            .as_ref()
            .map(|watch| watch.file().to_path_buf())
    }

    #[cfg(feature = "test-support")]
    pub(crate) fn project_watcher_sees_config_for_test(&self) -> bool {
        self.project_watcher_sees_config.load(Ordering::Acquire)
    }

    #[cfg(any(test, feature = "test-support"))]
    pub(crate) fn wait_for_watch_attachment(&self) {
        let deadline = Instant::now() + Duration::from_secs(15);
        let attachments: Vec<_> = {
            let watches = self.watches.lock();
            [watches.user.as_ref(), watches.project_fallback.as_ref()]
                .into_iter()
                .flatten()
                .map(|watch| (watch.file.clone(), Arc::clone(&watch.attached)))
                .collect()
        };
        for (file, attachment) in attachments {
            let (attached, _) = attachment
                .1
                .wait_timeout_while(
                    attachment.0.lock().unwrap(),
                    deadline.saturating_duration_since(Instant::now()),
                    |attached| !*attached,
                )
                .unwrap();
            assert!(
                *attached,
                "config watch did not attach to {}",
                file.display()
            );
        }
    }
}

/// Start or stop this root's own file watches to match its state: a user-file
/// watch when the context owns one (standalone), and a project-file watch when
/// the project watcher does not cover the selected file's directory. Legacy
/// files always retain a direct watch because the coverage flag certifies only
/// the extra `.cortexkit` watch, not legacy directories or symlink targets.
pub fn sync_config_watches(ctx: &AppContext) {
    if config_watches_disabled(ctx) {
        return;
    }
    if let Some(dispatch) = ctx.config_live().daemon_watches.get() {
        let _ = dispatch.request(false);
    } else {
        sync_config_watches_now(ctx, false, false);
    }
}

fn sync_config_watches_now(ctx: &AppContext, daemon: bool, catch_up: bool) {
    let generation = ctx.configure_generation();
    let state = ctx.config_live();
    let Some(sources) = state.sources() else {
        return;
    };
    let shared_project_file = sources.project.path.as_ref().is_some_and(|path| {
        path.file_name() == Some(std::ffi::OsStr::new(CONFIG_FILE_NAME))
            && path.parent().and_then(Path::file_name) == Some(std::ffi::OsStr::new(".cortexkit"))
    });
    let covered = shared_project_file
        && ctx.watcher_runtime_active()
        && state.project_watcher_sees_config.load(Ordering::Acquire)
        && !sources
            .project
            .path
            .as_ref()
            .is_some_and(|path| config_path_is_symlink(path));
    let wanted_user = sources
        .owns_user_watch
        .then_some(sources.user.path.clone())
        .flatten();
    let wanted_project = (!covered).then_some(sources.project.path.clone()).flatten();
    let start = |path, project| {
        let check =
            daemon.then(|| Box::new(state.attach_check(project)) as Box<dyn FnOnce() + Send>);
        ConfigFileWatch::start_for_root(path, state.signal(), ctx.index_watcher_counters(), check)
    };
    if !daemon {
        let mut watches = state.watches.lock();
        if watches.user.as_ref().map(ConfigFileWatch::file) != wanted_user.as_deref() {
            watches.user = wanted_user.map(|path| start(path, false));
        }
        if watches.project_fallback.as_ref().map(ConfigFileWatch::file) != wanted_project.as_deref()
        {
            watches.project_fallback = wanted_project.map(|path| start(path, true));
        }
        return;
    }
    let (replace_user, replace_project) = {
        let watches = state.watches.lock();
        (
            watches.user.as_ref().map(ConfigFileWatch::file) != wanted_user.as_deref(),
            watches.project_fallback.as_ref().map(ConfigFileWatch::file)
                != wanted_project.as_deref(),
        )
    };
    // Neither the watch slots nor the lifecycle gate may be held while the OS
    // starts threads. A concurrent unbind must be able to take the old handles.
    let user = replace_user.then(|| wanted_user.map(|path| start(path, false)));
    let project = replace_project.then(|| wanted_project.map(|path| start(path, true)));
    let check_user = sources.owns_user_watch && !matches!(&user, Some(Some(_)));
    let check_project = !matches!(&project, Some(Some(_)));
    let installed = ctx.run_if_subc_bound_generation(generation, || {
        let mut watches = state.watches.lock();
        if let Some(user) = user {
            watches.user = user;
        }
        if let Some(project) = project {
            watches.project_fallback = project;
        }
    });
    if catch_up && installed.is_some() {
        // Existing watches may not have seen an edit between the bind's file
        // read and publication. New watches check when they attach instead.
        if check_user {
            check_config_tier(&sources.user, &state.signal);
        }
        if check_project {
            check_config_tier(&sources.project, &state.signal);
        }
    }
}

/// Whether this process starts no config file watches of its own.
///
/// The integration suite spawns hundreds of `aft` processes with
/// `AFT_TEST_DISABLE_FILE_WATCHER=1` because OS watch registration can hang
/// under that load; the same switch covers these watches. Unit tests start
/// none either, unless a test turns them on, so the hundreds of configure unit
/// tests do not each leave a watch thread behind. The reload itself still
/// runs when asked.
fn config_watches_disabled(_ctx: &AppContext) -> bool {
    if std::env::var("AFT_TEST_DISABLE_FILE_WATCHER").is_ok_and(|value| value == "1") {
        return true;
    }
    let is_unit_test = cfg!(test);
    #[cfg(feature = "test-support")]
    let is_unit_test = is_unit_test || _ctx.app().has_isolated_test_storage();
    is_unit_test && !CONFIG_WATCHES_ENABLED_FOR_TEST.load(Ordering::Acquire)
}

static CONFIG_WATCHES_ENABLED_FOR_TEST: AtomicBool = AtomicBool::new(false);

#[cfg(any(test, feature = "test-support"))]
pub(crate) fn enable_config_watches_for_test() {
    CONFIG_WATCHES_ENABLED_FOR_TEST.store(true, Ordering::Release);
}

/// What one reload did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReloadOutcome {
    /// No configure has run for this root yet.
    NotConfigured,
    /// The files hold the text that was applied last.
    Unchanged,
    /// A file could not be used; the last valid configuration stays.
    Kept { reason: String },
    /// The files were re-resolved. `applied` may be empty when only deferred
    /// keys changed.
    Reloaded {
        applied: Vec<&'static str>,
        deferred: Vec<&'static str>,
        dropped: Vec<String>,
        /// Security keys a project edit would have loosened; they keep their
        /// published value until the next connect.
        held: Vec<&'static str>,
    },
}

/// Run a pending reload for `ctx` if its debounce has elapsed.
pub fn drain_config_reload(ctx: &AppContext) -> Option<ReloadOutcome> {
    if !ctx.config_live().signal.take_if_due() {
        return None;
    }
    Some(reload_config_now(ctx))
}

enum TierRead {
    Use(TierSource),
    Error(String),
}

fn read_tier(recorded: &TierSource) -> TierRead {
    let Some(path) = recorded.path.as_ref() else {
        return TierRead::Use(recorded.clone());
    };
    // Shared open plus a bounded read, so a file that a tool or editor is
    // replacing is never held against that replacement on Windows.
    let read = crate::config::open_config_file(path)
        .and_then(|file| crate::subc_config::read_bounded_config(file, CONFIG_READ_LIMIT));
    match read {
        Ok(text) => TierRead::Use(TierSource {
            text: Some(if recorded.tier == "user" {
                crate::config_fix::loaded_user_text(text)
            } else {
                text
            }),
            from_file: true,
            ..recorded.clone()
        }),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            if recorded.tier == "project" && recorded.from_file && recorded.text.is_some() {
                // A successfully absent project file removes that tier. The
                // user tier stays intact and is resolved as the new base.
                TierRead::Use(TierSource {
                    text: None,
                    from_file: true,
                    ..recorded.clone()
                })
            } else if recorded.from_file && recorded.text.is_some() {
                TierRead::Error(format!("{} was deleted", path.display()))
            } else {
                TierRead::Use(recorded.clone())
            }
        }
        Err(error) => TierRead::Error(format!("cannot read {}: {error}", path.display())),
    }
}

fn check_config_tier(recorded: &TierSource, signal: &ConfigReloadSignal) {
    if !matches!(read_tier(recorded), TierRead::Use(current) if &current == recorded) {
        signal.request_now();
    }
}

fn tier_for(source: &TierSource) -> Option<ConfigTier> {
    let text = source.text.as_ref()?;
    Some(ConfigTier {
        tier: source.tier.to_string(),
        source: source
            .path
            .as_ref()
            .filter(|_| source.from_file)
            .map(|path| path.to_string_lossy().into_owned())
            .unwrap_or_else(|| format!("{} tier", source.tier)),
        doc: text.clone(),
    })
}

impl AppContext {
    /// The person's current `file_access.outside_project` for a session on
    /// `harness`. A policy built for another session than the calling one,
    /// such as the head of a worker, must not use the configuration stored
    /// when that session was bound: the setting may have changed since. Only
    /// the person's own settings hold it, so a context can answer for any
    /// session. The harness matters because each can have its own value.
    #[doc(hidden)]
    pub fn current_outside_project(
        &self,
        harness: Option<&crate::harness::Harness>,
    ) -> crate::config::OutsideProject {
        let published = self.config_unpinned();
        let current = published.file_access.outside_project;
        if published.harness.as_ref() == harness {
            return current;
        }
        let Some(sources) = self.config_live().sources() else {
            return current;
        };
        let user = match &sources.approved_user {
            Some(approved) => Some(approved.snapshot()),
            None => tier_for(&sources.user),
        };
        let connection = self.app().subc_connection_file();
        let resolved = crate::config_resolve::resolve_config_for_mode(
            user.as_slice(),
            harness,
            ConfigMode::from_daemon_connection(connection.as_deref()),
        );
        if resolved.errors.is_empty() {
            resolved.config.file_access.outside_project
        } else {
            current
        }
    }
}

/// Re-read the config files for `ctx` and apply the live keys that changed.
pub fn reload_config_now(ctx: &AppContext) -> ReloadOutcome {
    let _reload = ctx.config_live().reload_lock.lock();
    let outcome = reload_config_inner(ctx);
    *ctx.config_live().last_outcome.lock() = Some(outcome.clone());
    outcome
}

#[doc(hidden)]
pub fn reload_daemon_settings(
    ctx: &AppContext,
    changed: &crate::subc_config::ApprovedUser,
) -> ReloadOutcome {
    let _reload = ctx.config_live().reload_lock.lock();
    let Some(source) = ctx
        .config_live()
        .sources()
        .and_then(|sources| sources.approved_user)
    else {
        return ReloadOutcome::NotConfigured;
    };
    if ctx.subc_unbound_quiesced() {
        return ReloadOutcome::NotConfigured;
    }
    // A project's cap limits its own language servers, not the shared pool.
    let user_lsp_limits = source.user_lsp_limits();
    let published = ctx.config_unpinned();
    if (
        published.lsp_user_max_servers,
        published.lsp_user_worker_rust_analyzers,
    ) != user_lsp_limits
    {
        ctx.update_config(|config| {
            (
                config.lsp_user_max_servers,
                config.lsp_user_worker_rust_analyzers,
            ) = user_lsp_limits;
        });
    }
    if !source.uses(changed) && !source.uses_user(changed) {
        return ReloadOutcome::NotConfigured;
    }
    let outcome = reload_config_inner_with(ctx, true);
    *ctx.config_live().last_outcome.lock() = Some(outcome.clone());
    outcome
}

#[doc(hidden)]
pub fn managed_index_update(
    ctx: &AppContext,
    changed: &crate::subc_config::ApprovedUser,
) -> Option<crate::config::IndexesConfig> {
    let sources = ctx.config_live().sources()?;
    let source = sources.approved_user?;
    if !source.uses(changed) {
        return None;
    }
    let published = ctx.config_unpinned();
    let resolved = crate::config_resolve::resolve_config_for_mode(
        &[source.snapshot()],
        (!sources.personal_project)
            .then_some(published.harness.as_ref())
            .flatten(),
        ConfigMode::Subc(None),
    );
    let indexes = resolved.config.indexes;
    (resolved.errors.is_empty() && indexes != published.indexes).then_some(indexes)
}

fn reload_config_inner(ctx: &AppContext) -> ReloadOutcome {
    reload_config_inner_with(ctx, false)
}

fn reload_config_inner_with(ctx: &AppContext, approved_only: bool) -> ReloadOutcome {
    let state = ctx.config_live();
    let bind_revision = state.bind_config_revision.load(Ordering::Acquire);
    let Some(sources) = state.sources() else {
        return ReloadOutcome::NotConfigured;
    };
    if approved_only && sources.approved_user.is_none() {
        return ReloadOutcome::NotConfigured;
    }
    // A project event can replace a previously regular config with a symlink.
    // The project watcher still covers the link, but not its external target.
    sync_config_watches(ctx);
    let root_label = ctx
        .config_unpinned()
        .project_root
        .as_ref()
        .map(|root| root.display().to_string())
        .unwrap_or_default();

    let installer_read_sequence = aft_base::lsp_install_state::installer_settings_read_sequence();
    let approved_view = sources
        .approved_user
        .as_ref()
        .map(|settings| settings.snapshot_with_project_bash());
    let user_read = approved_view.as_ref().map_or_else(
        || read_tier(&sources.user),
        |(tier, _)| {
            TierRead::Use(TierSource {
                text: Some(tier.doc.clone()),
                ..sources.user.clone()
            })
        },
    );
    let published = ctx.config_unpinned();
    let active_harness = |config: &Config| {
        if sources.personal_project {
            None
        } else {
            config.harness.clone()
        }
    };
    let harness = active_harness(&published);
    let connection = ctx.app().subc_connection_file();
    let mode = ConfigMode::from_daemon_connection(connection.as_deref());
    let approved = sources
        .approved_user
        .as_ref()
        .map(|user| (user, user.user_snapshot_with_provenance()));
    let history = local_history::HistoryReload::read(
        &user_read,
        approved.as_ref(),
        harness.as_ref(),
        published.harness.as_ref(),
        mode,
        bind_revision,
    );
    let managed_history = sources.approved_user.is_some();
    let keep_history_off = || history.keep_off(ctx, &published, managed_history);
    // A malformed on-disk project edit must not prevent an approved user
    // change from applying. The project watcher validates that edit separately.
    let project_read = if approved_only {
        TierRead::Use(sources.project.clone())
    } else {
        read_tier(&sources.project)
    };
    let (user, project) = match (user_read, project_read) {
        (TierRead::Use(user), TierRead::Use(project)) => (user, project),
        (TierRead::Error(reason), _) => {
            keep_history_off();
            ctx.update_config(|config| config.cache_config_unknown = Some(reason.clone()));
            return keep_last_good(ctx, &root_label, reason);
        }
        (_, TierRead::Error(reason)) => {
            keep_history_off();
            return keep_last_good(ctx, &root_label, reason);
        }
    };
    // A held loosening is released once the project file is restored to the
    // text whose security settings were previously published.
    let was_holding = state.project_hold_active.load(Ordering::Acquire);
    let holding = was_holding && project.text != sources.project.text;
    if was_holding && !holding {
        state.project_hold_active.store(false, Ordering::Release);
    }
    let formatting_user = approved
        .as_ref()
        .map(|(_, snapshot)| snapshot.tier.clone())
        .or_else(|| tier_for(&user));
    let user_formatting =
        crate::config::UserFormatting::resolve(formatting_user.as_ref(), harness.as_ref(), mode);
    let head_source_unchanged = sources.approved_user.as_ref().is_none_or(|approved| {
        // A user may remove their explicit Off while the merged project view
        // still says Off. Re-resolve when only the setting's origin changed.
        let mut current = published.as_ref().clone();
        approved.restore_head_profile_source(&mut current, harness.as_ref());
        current.sandbox.profile_explicit.head_off_from_project
            == published.sandbox.profile_explicit.head_off_from_project
    });
    // The project view can hide an invalid user setting as well as a changed one.
    // Validate the distinct user document before treating the reload as a no-op.
    if let Some((_, snapshot)) = &approved {
        if user.text.as_ref() != Some(&snapshot.tier.doc) {
            if let Some(reason) =
                crate::config_resolve::strict_tier_error(&snapshot.tier, published.harness.as_ref())
                    .or_else(|| history.rejection())
            {
                keep_history_off();
                return keep_last_good(ctx, &root_label, reason);
            }
        }
    }
    if !was_holding
        && user.text == sources.user.text
        && project.text == sources.project.text
        && user_formatting == published.user_formatting
        && head_source_unchanged
        && history.enabled_after(published.backup.enabled) == published.backup.enabled
    {
        if !history.is_current(ctx, &published) {
            return ReloadOutcome::Unchanged;
        }
        // The base local-history setting can change without changing the
        // flattened config, for example while the bound host is opted out.
        if !managed_history {
            let runtime = ctx.bind_history_runtime(&storage_of(&published));
            let result = finish_history_commit(ctx, &runtime, || {
                ctx.while_config_current(&published, || {
                    runtime.commit(history.observation.clone(), false)
                })
            });
            if let Some(Err(error)) = result {
                return keep_last_good(
                    ctx,
                    &root_label,
                    format!("could not commit local history: {error}"),
                );
            }
        }
        // The texts match, but a tier relayed on the wire may now come from
        // its file; record that so a later deletion of the file is noticed.
        if let Some(record) = state.sources.lock().as_mut() {
            record.user.from_file = user.from_file;
            record.project.from_file = project.from_file;
        }
        state.last_error.lock().take();
        // A failed read did not change the last-good text. Restoring those exact
        // bytes must revalidate the cache root rather than retain its error flag.
        if ctx.config_unpinned().cache_config_unknown.is_some() {
            ctx.update_config(|config| {
                config.cache_config_unknown = None;
                crate::root_cache::prepare_cache_root(config);
            });
        }
        // Use the settings we actually read, not a Config that a concurrent
        // configure may have published from a different user observation.
        let tiers: Vec<_> = tier_for(&user).into_iter().collect();
        let mut observed = Config::default();
        let diagnostics = crate::config_resolve::resolve_config_onto_with_diagnostics_for_harness(
            &tiers,
            harness.as_ref(),
            &mut observed,
        );
        if diagnostics.errors.is_empty() {
            ctx.app()
                .post_lsp_install_settings(installer_read_sequence, &observed);
        }
        return ReloadOutcome::Unchanged;
    }
    let project_changed = project.text != sources.project.text;
    // What the config would resolve to if the user tier changed but the project
    // tier stayed at its last accepted text. A project edit or deletion may
    // tighten this security floor, but cannot loosen it live.
    let user_only_tiers: Vec<ConfigTier> = [&user, &sources.project]
        .into_iter()
        .filter_map(tier_for)
        .collect();

    let tiers: Vec<ConfigTier> = [&user, &project].into_iter().filter_map(tier_for).collect();
    for tier in &tiers {
        if let Some(reason) = crate::config_resolve::strict_tier_error(tier, harness.as_ref()) {
            keep_history_off();
            // An invalid edit keeps the last good config; caches turn off only
            // when the edit leaves the cache location itself unknown.
            if tier.tier == "user" {
                if let Some(unknown) = crate::config_resolve::cache_location_config_error(tier) {
                    ctx.update_config(|config| config.cache_config_unknown = Some(unknown));
                }
            }
            return keep_last_good(ctx, &root_label, reason);
        }
    }

    // A configure that publishes between the read and the swap wins; the
    // resolve is then repeated once against its snapshot.
    let mut attempts = 0;
    let (applied, deferred, dropped, held) = loop {
        attempts += 1;
        let published = ctx.config_unpinned();
        let harness = active_harness(&published);
        let mut candidate = published.as_ref().clone();
        let diagnostics = resolve_config_onto_with_diagnostics_for_mode(
            &tiers,
            harness.as_ref(),
            &mut candidate,
            mode,
        );
        if !diagnostics.errors.is_empty() {
            history.keep_off(ctx, &published, managed_history);
            return keep_last_good(
                ctx,
                &root_label,
                format!("configuration rejected: {}", diagnostics.errors.join(", ")),
            );
        }
        if let Some(settings) = &sources.approved_user {
            if let Some((_, Some(project))) = &approved_view {
                project.apply(&mut candidate, harness.as_ref());
            }
            settings.restore_head_profile_source(&mut candidate, harness.as_ref());
            (
                candidate.lsp_user_max_servers,
                candidate.lsp_user_worker_rust_analyzers,
            ) = settings.user_lsp_limits();
        }
        let dropped: Vec<String> = diagnostics
            .dropped
            .iter()
            .map(|drop| format!("{} ({})", drop.key, drop.reason))
            .collect();
        let held = if project_changed || holding {
            let mut floor = published.as_ref().clone();
            let user_only_diagnostics = resolve_config_onto_with_diagnostics_for_mode(
                &user_only_tiers,
                harness.as_ref(),
                &mut floor,
                mode,
            );
            // The previous project text was accepted when it was applied; if
            // it no longer resolves, the published config is the floor.
            if !user_only_diagnostics.errors.is_empty() {
                floor = published.as_ref().clone();
            }
            // Only the user tier can set this policy. Don't apply a concurrent
            // user loosening until the project text is unchanged again.
            floor.file_access.outside_project = published.file_access.outside_project;
            // While a hold is active the published values carry hardening
            // from project texts that were never recorded; keep all of it.
            if holding {
                hold_project_loosening(&mut floor, &published);
            }
            hold_project_loosening(&mut candidate, &floor)
        } else {
            Vec::new()
        };
        if !history.is_current(ctx, &published) {
            return ReloadOutcome::Unchanged;
        }
        candidate.backup.enabled = history.enabled_after(published.backup.enabled);
        let mut live = apply_live_config(&published, &candidate, &sources.connected);
        live.next.user_formatting = crate::config::UserFormatting::resolve(
            formatting_user.as_ref(),
            harness.as_ref(),
            mode,
        );
        if sources.approved_user.is_some()
            && published.experimental_bash_compress != candidate.experimental_bash_compress
        {
            live.next.experimental_bash_compress = candidate.experimental_bash_compress;
            live.applied.push("bash.compress");
            live.deferred.retain(|key| *key != "bash.compress");
        }
        if sources.approved_user.is_some()
            && published.experimental_lsp_ty != candidate.experimental_lsp_ty
        {
            live.next.experimental_lsp_ty = candidate.experimental_lsp_ty;
            live.applied.push("experimental.lsp_ty");
            live.deferred.retain(|key| *key != "experimental.lsp_ty");
        }
        let runtime = (!managed_history).then(|| ctx.bind_history_runtime(&storage_of(&published)));
        if !live.should_publish(&published) {
            if let Some(runtime) = &runtime {
                let result = finish_history_commit(ctx, runtime, || {
                    ctx.while_config_current(&published, || {
                        runtime.commit(history.observation.clone(), false)
                    })
                });
                if let Some(Err(error)) = result {
                    return keep_last_good(
                        ctx,
                        &root_label,
                        format!("could not commit local history: {error}"),
                    );
                }
            }
            ctx.app()
                .post_lsp_install_settings(installer_read_sequence, &live.next);
            break (live.applied, live.deferred, dropped, held);
        }
        let mut history_result = Ok(());
        let publish = || {
            ctx.publish_config_after_check(&published, live.next, || {
                // Validate again under the publication barrier; a configure that
                // won the race must not leave the losing candidate's generation.
                if !history.is_current(ctx, &published) {
                    return false;
                }
                if let Some(runtime) = &runtime {
                    history_result = runtime.commit(history.observation.clone(), false);
                }
                true
            })
        };
        let next = if let Some(runtime) = &runtime {
            finish_history_commit(ctx, runtime, publish)
        } else {
            publish()
        };
        if let Some(next) = next {
            ctx.app()
                .post_lsp_install_settings(installer_read_sequence, &next);
            push_live_setters(ctx, &published, &next);
            if let Err(error) = history_result {
                return keep_last_good(
                    ctx,
                    &root_label,
                    format!("could not commit local history: {error}"),
                );
            }
            break (live.applied, live.deferred, dropped, held);
        }
        if attempts >= 2 {
            // Two configures in a row published meanwhile; each of them read
            // the files itself, so there is nothing left to apply.
            return ReloadOutcome::Unchanged;
        }
    };

    // The files resolved cleanly, so the cache location is known again even
    // though the text differs from the last good text. Clear the flag an
    // earlier unreadable or invalid user file set and recheck the cache
    // location the session connected with. Only the flag is cleared: a
    // changed `storage.cache_dir` stays deferred until the next connect.
    if ctx.config_unpinned().cache_config_unknown.is_some() {
        ctx.update_config(|config| {
            config.cache_config_unknown = None;
            crate::root_cache::prepare_cache_root(config);
        });
    }

    {
        let mut record = state.sources.lock();
        state.clear_applied_bind_snapshot();
        if let Some(record) = record.as_mut() {
            record.prepared_bind_snapshot_id = None;
            record.user = user;
            // While a project loosening is held, keep the project text the
            // held values came from as the reference, so later reloads keep
            // holding it until a connect resolves the files afresh.
            if held.is_empty() {
                record.project = project;
            }
            state
                .personal_config_revision
                .fetch_add(1, Ordering::Release);
        }
        if !held.is_empty() {
            state.project_hold_active.store(true, Ordering::Release);
        }
    }
    state.last_error.lock().take();
    log_reload(&root_label, &applied, &deferred, &dropped, &held);
    ReloadOutcome::Reloaded {
        applied,
        deferred,
        dropped,
        held,
    }
}

mod personal_routes;
pub use personal_routes::personal_route_config;

/// Keep every security key of `candidate` at least as strict as in `floor`,
/// and name the keys that were held back.
///
/// `floor` is what the files resolve to with the previously accepted project
/// text, so a project edit or deletion can add hardening but cannot remove it
/// live. The next connect resolves the files afresh and applies a held loosening.
fn hold_project_loosening(candidate: &mut Config, floor: &Config) -> Vec<&'static str> {
    let mut held = Vec::new();
    if candidate.lsp_max_servers > floor.lsp_max_servers {
        candidate.lsp_max_servers = floor.lsp_max_servers;
        held.push("lsp.max_servers");
    }
    if candidate.lsp_worker_rust_analyzers > floor.lsp_worker_rust_analyzers {
        candidate.lsp_worker_rust_analyzers = floor.lsp_worker_rust_analyzers;
        held.push("lsp.worker_rust_analyzers");
    }
    if candidate.lsp_idle_minutes > floor.lsp_idle_minutes {
        candidate.lsp_idle_minutes = floor.lsp_idle_minutes;
        held.push("lsp.idle_minutes");
    }
    if floor.lsp_idle_shutdown && !candidate.lsp_idle_shutdown {
        candidate.lsp_idle_shutdown = true;
        held.push("lsp.idle_shutdown");
    }
    let next = &mut candidate.inspect.categories;
    let before = &floor.inspect.categories;
    macro_rules! keep_off {
        ($field:ident, $key:literal) => {
            if !before.$field && next.$field {
                next.$field = false;
                held.push($key);
            }
        };
    }
    keep_off!(diagnostics, "inspect.categories.diagnostics");
    keep_off!(todos, "inspect.categories.todos");
    keep_off!(dead_code, "inspect.categories.dead_code");
    keep_off!(unused_exports, "inspect.categories.unused_exports");
    keep_off!(duplicates, "inspect.categories.duplicates");
    keep_off!(cycles, "inspect.categories.cycles");
    keep_off!(complexity, "inspect.categories.complexity");
    if candidate.file_access.outside_project < floor.file_access.outside_project {
        candidate.file_access.outside_project = floor.file_access.outside_project;
        held.push("file_access.outside_project");
    }
    if !floor.url_fetch_allow_private && candidate.url_fetch_allow_private {
        candidate.url_fetch_allow_private = false;
        held.push("url_fetch_allow_private");
    }
    macro_rules! hold_sandbox_profile {
        ($role:ident, $worker:literal) => {
            // An explicit profile can refuse commands where its implicit
            // default would run unsandboxed. Compare without assuming a route
            // can ask the person to approve a command outside its sandbox.
            if candidate.sandbox.profile.$role < floor.sandbox.profile.$role
                || (floor.sandbox.profile_explicit.$role
                    && !candidate.sandbox.profile_explicit.$role
                    && effective_profile_mode(&candidate.sandbox, $worker, false)
                        < effective_profile_mode(&floor.sandbox, $worker, false))
            {
                candidate.sandbox.profile.$role = floor.sandbox.profile.$role;
                candidate.sandbox.profile_explicit.$role = floor.sandbox.profile_explicit.$role;
                held.push(concat!("sandbox.profile.", stringify!($role)));
            }
        };
    }
    hold_sandbox_profile!(worker, true);
    hold_sandbox_profile!(head, false);
    if held.last() == Some(&"sandbox.profile.head") {
        candidate.sandbox.profile_explicit.head_off_from_project =
            floor.sandbox.profile_explicit.head_off_from_project;
    }
    if floor.sandbox.close_cortexkit_data && !candidate.sandbox.close_cortexkit_data {
        candidate.sandbox.close_cortexkit_data = true;
        held.push("sandbox.close_cortexkit_data");
    }
    if floor.sandbox.worker_escape_route == SandboxWorkerEscapeRoute::Person
        && candidate.sandbox.worker_escape_route == SandboxWorkerEscapeRoute::Head
    {
        candidate.sandbox.worker_escape_route = SandboxWorkerEscapeRoute::Person;
        held.push("sandbox.worker_escape_route");
    }
    if floor.bash.disclaim_privacy && !candidate.bash.disclaim_privacy {
        candidate.bash.disclaim_privacy = true;
        held.push("bash.disclaim_privacy");
    }
    let missing_denies: Vec<PathBuf> = floor
        .sandbox
        .read_deny
        .iter()
        .filter(|path| !candidate.sandbox.read_deny.contains(path))
        .cloned()
        .collect();
    if !missing_denies.is_empty() {
        candidate.sandbox.read_deny.extend(missing_denies);
        held.push("sandbox.read_deny");
    }
    let missing_denies: Vec<PathBuf> = floor
        .sandbox
        .write_deny
        .iter()
        .filter(|path| !candidate.sandbox.write_deny.contains(path))
        .cloned()
        .collect();
    if !missing_denies.is_empty() {
        candidate.sandbox.write_deny.extend(missing_denies);
        held.push("sandbox.write_deny");
    }
    let before = candidate.sandbox.write_allow.len();
    candidate
        .sandbox
        .write_allow
        .retain(|path| floor.sandbox.write_allow.contains(path));
    if candidate.sandbox.write_allow.len() != before {
        held.push("sandbox.write_allow");
    }
    held
}

fn keep_last_good(ctx: &AppContext, root_label: &str, reason: String) -> ReloadOutcome {
    let mut last = ctx.config_live().last_error.lock();
    if last.as_deref() != Some(reason.as_str()) {
        crate::slog_error!(
            "config reload root={}: {}; keeping the last valid configuration",
            root_label,
            reason
        );
        *last = Some(reason.clone());
    }
    ReloadOutcome::Kept { reason }
}

fn log_reload(root: &str, applied: &[&str], deferred: &[&str], dropped: &[String], held: &[&str]) {
    let mut line = reload_log_line(root, applied, deferred, dropped);
    if !held.is_empty() {
        line.push_str(&format!(
            " held=[{}] (not loosened while a project edit is held; the next connect applies them)",
            held.join(",")
        ));
    }
    if applied.is_empty() && deferred.is_empty() && held.is_empty() {
        crate::slog_debug!("{}", line);
    } else {
        crate::slog_info!("{}", line);
    }
}

/// The one log line a reload writes: the keys applied now, the changed keys
/// waiting for the next connect, and project values the trust boundary dropped.
pub fn reload_log_line(
    root: &str,
    applied: &[&str],
    deferred: &[&str],
    dropped: &[String],
) -> String {
    let mut line = format!("config reload root={root}");
    if !applied.is_empty() {
        line.push_str(&format!(" applied=[{}]", applied.join(",")));
    }
    if !deferred.is_empty() {
        line.push_str(&format!(
            " deferred=[{}] (deferred keys apply on next connect/restart)",
            deferred.join(",")
        ));
    }
    if !dropped.is_empty() {
        line.push_str(&format!(
            " dropped=[{}] (project may only tighten)",
            dropped.join(",")
        ));
    }
    if applied.iter().any(|key| key.starts_with("sandbox.")) {
        line.push_str("; running background tasks keep the sandbox they started with");
    }
    line
}

/// Publish policies shared by all roots. Apply them on configure and reload,
/// not when an unbound context is created with default settings.
pub(crate) fn publish_process_settings(config: &Config) {
    aft_store::sync::set_macos_full_sync(config.durability.macos_full_sync);
    crate::memory::profile::publish(config.memory);
    aft_base::give_way::set_indexing_requested(
        config.bash.priority == crate::config::CommandPriority::Low,
    );
}

/// Call the setters that copy a changed live key into a component that keeps
/// its own copy.
fn push_live_setters(ctx: &AppContext, before: &Config, after: &Config) {
    if before.semantic.documents != after.semantic.documents
        || before.semantic.api_key != after.semantic.api_key
        || before.search != after.search
        || before.sandbox.read_deny != after.sandbox.read_deny
    {
        if let Some(checkout) = ctx.data_checkout() {
            checkout.refresh_document_policy(ctx);
        }
    }
    if before.semantic.api_key != after.semantic.api_key {
        if let Some(checkout) = ctx.data_checkout() {
            checkout.configure_meaning(ctx.data_meaning_config().as_ref());
        }
        if let Some(session) = after
            .project_root
            .as_deref()
            .and_then(crate::parent_search::session_for_root)
        {
            session.update_embedding_key(&after.semantic);
        }
    }
    if before.experimental_bash_compress != after.experimental_bash_compress {
        ctx.sync_bash_compress_flag();
    }
    if before.formatter != after.formatter || before.checker != after.checker {
        crate::format::clear_tool_cache_for_root(after.project_root.as_deref());
    }
    if before.backup.max_file_size != after.backup.max_file_size {
        // Keep the session's configured undo depth. The file size limit does
        // not decide whether local history is on.
        let mut backup = ctx.backup().lock();
        let enabled = backup.policy().enabled;
        backup.set_policy(crate::backup::BackupPolicy {
            enabled,
            max_depth: after
                .backup
                .max_depth
                .unwrap_or(crate::config::DEFAULT_MAX_UNDO_DEPTH),
            max_file_size: Some(
                after
                    .backup
                    .max_file_size
                    .unwrap_or(crate::config::DEFAULT_MAX_BACKUP_FILE_SIZE),
            ),
        });
    }
    if before.bash_long_running_reminder_enabled != after.bash_long_running_reminder_enabled
        || before.bash_long_running_reminder_interval_ms
            != after.bash_long_running_reminder_interval_ms
    {
        ctx.bash_background().configure_long_running_reminders(
            after.bash_long_running_reminder_enabled,
            after.bash_long_running_reminder_interval_ms,
        );
    }
    if before.inspect.enabled != after.inspect.enabled
        || before.inspect.categories != after.inspect.categories
    {
        ctx.reset_tier2_refresh_scheduler();
    }
    if before.git.co_author == "off" && after.git.co_author != "off" {
        let storage_root = crate::storage_path::storage_dir(after.storage_dir.as_deref());
        if let Err(error) = crate::agent_child_env::ensure_git_hooks(&storage_root) {
            crate::slog_warn!("config reload: could not install git hooks: {}", error);
        }
    }
}

/// The published config with only the live keys changed, and the names of the
/// changed keys by class.
#[derive(Debug, Clone)]
pub struct LiveApply {
    pub next: Config,
    pub applied: Vec<&'static str>,
    pub deferred: Vec<&'static str>,
}

impl LiveApply {
    fn should_publish(&self, published: &Config) -> bool {
        !self.applied.is_empty()
            || self.next.user_formatting != published.user_formatting
            || self.next.lsp_install_disabled != published.lsp_install_disabled
    }
}

macro_rules! restart_settings {
    ($field:ident) => {
        $field!("edit_mode", hashline_enabled);
        $field!("disabled_tools", disabled_tools);
        $field!("secrets.local.enabled", secrets);
        $field!("indexes.trigram", indexes.trigram);
        $field!("indexes.semantic", indexes.semantic);
        $field!("indexes.callgraph", indexes.callgraph);
        $field!("index.roots", index.roots);
        $field!("backup.max_depth", backup.max_depth);
        $field!("bash.compress", experimental_bash_compress);
        $field!("bash.background", experimental_bash_background);
        $field!("bash.detach_on_user_message", bash.detach_on_user_message);
        $field!("bash.powershell_tool", bash.powershell_tool);
        $field!("storage.cache_dir", cache_dir);
        $field!("storage.cache_dir", cache_dir_opt_out);
        $field!("lsp.servers", lsp_servers);
        $field!("lsp.servers", invalid_lsp_initialization_options);
        $field!("lsp.disabled", disabled_lsp);
        $field!("experimental.lsp_ty", experimental_lsp_ty);
        $field!("semantic.backend", semantic.backend);
        $field!("semantic.backend", semantic.synapse_builtin_fallback);
        $field!("semantic.model", semantic.model);
        $field!("semantic.base_url", semantic.base_url);
        $field!("semantic.timeout_ms", semantic.timeout_ms);
        $field!("semantic.max_batch_size", semantic.max_batch_size);
        $field!("semantic.max_input_tokens", semantic.max_input_tokens);
        $field!("semantic.max_files", semantic.max_files);
        $field!("subc.connection_file", semantic.subc_connection_file);
        $field!("github.read", github.read);
        $field!("github.write", github.write);
        $field!("gh_shim.binary_path", gh_shim.binary_path);
        $field!("remote_exec.default_demand", remote_exec.default_demand);
    };
}

#[doc(hidden)]
pub fn restart_required(key: &str) -> bool {
    macro_rules! check {
        ($path:literal, $($field:ident).+) => {
            if key == $path
                || key
                    .strip_prefix($path)
                    .is_some_and(|suffix| suffix.starts_with('.'))
            {
                return true;
            }
        };
    }
    restart_settings!(check);
    false
}

/// Copy the live keys that differ from `published` out of `candidate`, and
/// list the deferred keys that differ from what the last configure resolved
/// (`connected`). Fields that describe the running process are never
/// compared: the candidate carries them over from the published config.
pub fn apply_live_config(published: &Config, candidate: &Config, connected: &Config) -> LiveApply {
    let mut next = published.clone();
    let mut applied = Vec::new();
    let mut deferred = Vec::new();

    macro_rules! live {
        ($key:expr, $($field:ident).+) => {
            if published.$($field).+ != candidate.$($field).+ {
                next.$($field).+ = candidate.$($field).+.clone();
                applied.push($key);
            }
        };
    }
    macro_rules! later {
        ($key:expr, $($field:ident).+) => {
            if connected.$($field).+ != candidate.$($field).+ && !deferred.contains(&$key) {
                deferred.push($key);
            }
        };
    }

    // Edit pipeline.
    live!("durability.macos_full_sync", durability.macos_full_sync);
    live!("format_on_edit", format_on_edit);
    live!("revision_reads", revision_reads);
    live!("documents.scans", documents_scans);
    live!("formatter_timeout_secs", formatter_timeout_secs);
    live!("type_checker_timeout_secs", type_checker_timeout_secs);
    live!("validate_on_edit", validate_on_edit);
    live!("formatter", formatter);
    live!("checker", checker);
    // Tool surface and path restriction.
    live!("dev.text_overrides", text_overrides);
    live!("file_access.outside_project", file_access.outside_project);
    live!("pi.external_access_ask", pi_external_access_ask);
    live!("url_fetch_allow_private", url_fetch_allow_private);
    // Indexes, views, callgraph, standing roots.
    live!("memory", memory);
    // Inspect.
    live!("inspect.enabled", inspect.enabled);
    live!("inspect.categories", inspect.categories);
    live!(
        "inspect.diagnostics_timeout_ms",
        inspect.diagnostics_timeout_ms
    );
    live!(
        "inspect.tier2_pass_timeout_ms",
        inspect.tier2_pass_timeout_ms
    );
    live!("inspect.duplicates.expected_mirrors", inspect.duplicates);
    // Idle, worktree, backup.
    live!("idle.root_ttl_minutes", idle.root_ttl_minutes);
    live!("idle.checkout_hours", idle.checkout_hours);
    live!("lsp.idle_minutes", lsp_idle_minutes);
    live!("lsp.idle_shutdown", lsp_idle_shutdown);
    live!("lsp.max_servers", lsp_max_servers);
    live!("lsp.max_servers", lsp_user_max_servers);
    live!("lsp.worker_rust_analyzers", lsp_worker_rust_analyzers);
    live!("lsp.worker_rust_analyzers", lsp_user_worker_rust_analyzers);
    live!("backup.enabled", backup.enabled);
    live!("backup.max_file_size", backup.max_file_size);
    // Sandbox: every spawn reads the snapshot its request pinned.
    macro_rules! sandbox_role {
        ($role:ident) => {
            if published.sandbox.profile.$role != candidate.sandbox.profile.$role
                || published.sandbox.profile_explicit.$role
                    != candidate.sandbox.profile_explicit.$role
            {
                next.sandbox.profile.$role = candidate.sandbox.profile.$role;
                next.sandbox.profile_explicit.$role = candidate.sandbox.profile_explicit.$role;
                applied.push(concat!("sandbox.profile.", stringify!($role)));
            }
        };
    }
    sandbox_role!(worker);
    sandbox_role!(head);
    if published.sandbox.profile_explicit.head_off_from_project
        != candidate.sandbox.profile_explicit.head_off_from_project
    {
        next.sandbox.profile_explicit.head_off_from_project =
            candidate.sandbox.profile_explicit.head_off_from_project;
        if !applied.contains(&"sandbox.profile.head") {
            applied.push("sandbox.profile.head");
        }
    }
    live!("sandbox.write_allow", sandbox.write_allow);
    live!("sandbox.write_deny", sandbox.write_deny);
    live!("sandbox.read_deny", sandbox.read_deny);
    live!("sandbox.close_cortexkit_data", sandbox.close_cortexkit_data);
    live!("sandbox.escape", sandbox.escape);
    live!("sandbox.programs", sandbox.programs);
    live!("sandbox.worker_escape_route", sandbox.worker_escape_route);
    // Bash runtime.
    live!("bash.enabled", bash.enabled);
    live!("bash.rewrite", experimental_bash_rewrite);
    live!("bash.priority", bash.priority);
    live!("bash.linux_scope", bash.linux_scope);
    live!(
        "bash.linux_scope_max_runtime_secs",
        bash.linux_scope_max_runtime_secs
    );
    live!("bash.memory_limit_mib", bash.memory_limit_mib);
    live!("bash.disclaim_privacy", bash.disclaim_privacy);
    live!("bash.foreground_wait_window_ms", foreground_wait_window_ms);
    live!("bash.host_fallback", bash.host_fallback);
    live!("bash.watch_sync_max_ms", bash.watch_sync_max_ms);
    live!("bash.worker_wait_max_ms", bash.worker_wait_max_ms);
    live!("bash.db_schema_hints", bash.db_schema_hints);
    live!("bash.changed_files", bash.changed_files);
    live!("bash.project_filters", bash.project_filters);
    live!("bash.env", bash.env);
    live!("shell.env_provider", shell.env_provider);
    // A project's `bash.env` values and the user's runon allowlist apply to
    // every later command, so an edit or a deletion must take effect without a
    // reconfigure instead of waiting for the next connection.
    live!("bash.project_env", bash.project_env);
    live!("bash.filters", bash.filters);
    live!("bash.filters", bash.project_filter_settings);
    live!(
        "bash.project_settings_stamped",
        bash.project_settings_stamped
    );
    live!("bash.runon_env", bash.runon_env);
    live!(
        "bash.long_running_reminder_enabled",
        bash_long_running_reminder_enabled
    );
    live!(
        "bash.long_running_reminder_interval_ms",
        bash_long_running_reminder_interval_ms
    );
    // LSP.
    live!("lsp.diagnostics_on_edit", diagnostics_on_edit);
    live!("lsp.auto_install", lsp_auto_install);
    live!("lsp.grace_days", lsp_grace_days);
    live!("lsp.versions", lsp_versions);
    // Installation honors the user list immediately. Language-server selection
    // still defers `lsp.disabled`, so do not report the same key as applied.
    next.lsp_install_disabled = candidate.lsp_install_disabled.clone();
    // Semantic search.
    live!("semantic.documents", semantic.documents);
    live!("semantic.query_timeout_ms", semantic.query_timeout_ms);
    live!("semantic.query_instruction", semantic.query_instruction);
    if published.semantic.base_url == candidate.semantic.base_url
        && published.semantic.backend == candidate.semantic.backend
    {
        live!("semantic.api_key", semantic.api_key);
    } else if published.semantic.api_key != candidate.semantic.api_key {
        // A provider change waits for reconnect. Never give the old endpoint
        // a credential the user meant for the new provider.
        deferred.push("semantic.api_key");
    }
    // Search reranking is read per request, so a change applies to the next
    // search.
    live!("search.rerank", search.rerank);
    // Integrations.
    live!("git.co_author", git.co_author);
    live!("github.shim", github.shim);
    // Unset and off differ too, although both read as `false`.
    if published.github.shim_automatic != candidate.github.shim_automatic {
        next.github.shim_automatic = candidate.github.shim_automatic;
        if !applied.contains(&"github.shim") {
            applied.push("github.shim");
        }
    }
    // The user switch and project refusal apply to the next call, even if
    // the caller still holds a catalog that offered runon. A later catalog
    // fetch reflects the new switch; the runner default waits for reconnect.
    live!("remote_exec.enabled", remote_exec.enabled);
    live!("remote_exec.project_off", remote_exec.project_off);

    restart_settings!(later);

    // `aft_search_registered` is derived from `disabled_tools`, which is
    // deferred, so it is never copied.
    LiveApply {
        next,
        applied,
        deferred,
    }
}

/// Compile-time completeness check for [`apply_live_config`]. Every `Config`
/// field, and every field of a struct whose keys are split between live and
/// deferred, is named here with no `..` rest pattern. Adding a field breaks
/// the build until it is classified above and listed here.
#[allow(dead_code)]
fn classification_is_exhaustive(config: &Config) {
    let Config {
        // Process state, carried over and never compared.
        project_root: _,
        validation_depth: _,
        max_symbol_depth: _,
        max_background_bash_tasks: _,
        bash_permissions: _,
        search_index_max_file_size: _,
        storage_dir: _,
        storage_lease: _,
        cache_unavailable: _,
        cache_config_unknown: _,
        cache_dir_configured: _,
        cache_epoch: _,
        cache_lease: _,
        harness: _,
        diagnostic_cache_size: _,
        aft_search_registered: _,
        // Resolved separately from the underlying user document during reload.
        user_formatting: _,
        // Classified in `apply_live_config`.
        durability: _,
        cache_dir: _,
        cache_dir_opt_out: _,
        formatter_timeout_secs: _,
        type_checker_timeout_secs: _,
        format_on_edit: _,
        revision_reads: _,
        documents_scans: _,
        hashline_enabled: _,
        validate_on_edit: _,
        formatter: _,
        checker: _,
        file_access: _,
        pi_external_access_ask: _,
        indexes,
        index: _,
        memory: _,
        experimental_bash_rewrite: _,
        experimental_bash_compress: _,
        experimental_bash_background: _,
        bash_long_running_reminder_enabled: _,
        bash_long_running_reminder_interval_ms: _,
        foreground_wait_window_ms: _,
        bash,
        shell,
        sandbox,
        semantic,
        search: _,
        inspect,
        backup,
        github,
        gh_shim: _,
        git: _,
        remote_exec,
        secrets: _,
        experimental_lsp_ty: _,
        lsp_servers: _,
        lsp_auto_install: _,
        lsp_grace_days: _,
        lsp_versions: _,
        lsp_install_disabled: _,
        invalid_lsp_initialization_options: _,
        disabled_lsp: _,
        diagnostics_on_edit: _,
        lsp_idle_minutes: _,
        lsp_idle_shutdown: _,
        lsp_max_servers: _,
        lsp_user_max_servers: _,
        lsp_worker_rust_analyzers: _,
        lsp_user_worker_rust_analyzers: _,
        url_fetch_allow_private: _,
        disabled_tools: _,
        text_overrides: _,
        idle,
    } = config;
    let crate::config::IndexesConfig {
        trigram: _,
        semantic: _,
        callgraph: _,
    } = indexes;
    let crate::config::BashConfig {
        changed_files: _,
        project_filters: _,
        enabled: _,
        host_fallback: _,
        detach_on_user_message: _,
        db_schema_hints: _,
        watch_sync_max_ms: _,
        worker_wait_max_ms: _,
        priority: _,
        linux_scope: _,
        linux_scope_max_runtime_secs: _,
        memory_limit_mib: _,
        disclaim_privacy: _,
        powershell_tool: _,
        env: _,
        project_env: _,
        filters: _,
        project_filter_settings: _,
        project_settings_stamped: _,
        runon_env: _,
    } = bash;
    let crate::config::ShellConfig { env_provider: _ } = shell;
    let crate::config::RemoteExecConfig {
        enabled: _,
        project_off: _,
        default_demand: _,
    } = remote_exec;
    let crate::config::SandboxConfig {
        profile: _,
        profile_explicit: _,
        write_allow: _,
        write_deny: _,
        read_deny: _,
        close_cortexkit_data: _,
        escape: _,
        programs: _,
        worker_escape_route: _,
    } = sandbox;
    let crate::config::SemanticBackendConfig {
        backend: _,
        documents: _,
        synapse_builtin_fallback: _,
        model: _,
        base_url: _,
        base_url_template: _,
        api_key: _,
        timeout_ms: _,
        query_timeout_ms: _,
        query_instruction: _,
        max_batch_size: _,
        max_input_tokens: _,
        max_files: _,
        subc_connection_file: _,
        // Set by configure after resolving; process state.
        local_cache_dir: _,
        route_project_root: _,
        route_harness: _,
    } = semantic;
    let crate::config::InspectConfig {
        enabled: _,
        diagnostics_timeout_ms: _,
        tier2_pass_timeout_ms: _,
        categories: _,
        duplicates: _,
    } = inspect;
    let crate::config::BackupConfig {
        enabled: _,
        max_depth: _,
        max_file_size: _,
    } = backup;
    let crate::config::GithubConfig {
        shim: _,
        shim_automatic: _,
        read: _,
        write: _,
    } = github;
    let crate::config::IdleConfig {
        root_ttl_minutes: _,
        checkout_hours: _,
    } = idle;
}

/// Non-recursive watches on a config file's directory and, for a symlink,
/// its resolved target's directory. Request a reload when the file changes.
///
/// When the directory does not exist yet, its parent is watched until it
/// appears. The watch runs on its own thread and stops shortly after the
/// value is dropped.
pub struct ConfigFileWatch {
    file: PathBuf,
    shutdown: Arc<AtomicBool>,
    #[cfg(any(test, feature = "test-support"))]
    attached: Arc<(std::sync::Mutex<bool>, std::sync::Condvar)>,
}

#[cfg(any(test, feature = "test-support"))]
thread_local! {
    // Captured when a watch is created, so only watches from this fixture wait.
    static CONFIG_WATCH_ATTACH_GATE: std::cell::RefCell<Option<Arc<(std::sync::Mutex<bool>, std::sync::Condvar)>>> = const { std::cell::RefCell::new(None) };
}

#[cfg(any(test, feature = "test-support"))]
pub(crate) fn with_config_watch_attach_gate<T>(
    gate: Arc<(std::sync::Mutex<bool>, std::sync::Condvar)>,
    run: impl FnOnce() -> T,
) -> T {
    struct Restore(Option<Arc<(std::sync::Mutex<bool>, std::sync::Condvar)>>);
    impl Drop for Restore {
        fn drop(&mut self) {
            CONFIG_WATCH_ATTACH_GATE.with(|slot| *slot.borrow_mut() = self.0.take());
        }
    }
    let _restore = Restore(CONFIG_WATCH_ATTACH_GATE.with(|slot| slot.replace(Some(gate))));
    run()
}

impl ConfigFileWatch {
    pub fn start(file: PathBuf, signal: Arc<ConfigReloadSignal>) -> Self {
        Self::start_with(file, Arc::new(move || signal.request()))
    }

    /// Watch `file` and call `on_change` when its state may have changed.
    pub fn start_with(file: PathBuf, on_change: Arc<dyn Fn() + Send + Sync>) -> Self {
        let counters = crate::context::watcher_counters_for_root(file.parent().unwrap_or(&file));
        Self::start_with_counters(file, on_change, counters, None)
    }

    /// Also invoke the callback after registration to catch edits before attachment.
    pub fn start_with_catch_up(file: PathBuf, on_change: Arc<dyn Fn() + Send + Sync>) -> Self {
        let counters = crate::context::watcher_counters_for_root(file.parent().unwrap_or(&file));
        let check = on_change.clone();
        Self::start_with_counters(file, on_change, counters, Some(Box::new(move || check())))
    }

    fn start_for_root(
        file: PathBuf,
        signal: Arc<ConfigReloadSignal>,
        counters: Arc<crate::context::WatcherCounters>,
        catch_up: Option<Box<dyn FnOnce() + Send>>,
    ) -> Self {
        Self::start_with_counters(file, Arc::new(move || signal.request()), counters, catch_up)
    }

    fn start_with_counters(
        file: PathBuf,
        on_change: Arc<dyn Fn() + Send + Sync>,
        counters: Arc<crate::context::WatcherCounters>,
        catch_up: Option<Box<dyn FnOnce() + Send>>,
    ) -> Self {
        let shutdown = Arc::new(AtomicBool::new(false));
        let thread_shutdown = Arc::clone(&shutdown);
        let thread_file = file.clone();
        #[cfg(any(test, feature = "test-support"))]
        let attached = Arc::new((std::sync::Mutex::new(false), std::sync::Condvar::new()));
        #[cfg(any(test, feature = "test-support"))]
        let thread_attached = attached.clone();
        #[cfg(any(test, feature = "test-support"))]
        let attach_gate = CONFIG_WATCH_ATTACH_GATE.with(|slot| slot.borrow().clone());
        let spawned = thread::Builder::new()
            .name("aft-config-watch".to_string())
            .spawn(move || {
                run_config_file_watch(
                    thread_file,
                    on_change,
                    thread_shutdown,
                    counters,
                    catch_up,
                    #[cfg(any(test, feature = "test-support"))]
                    thread_attached,
                    #[cfg(any(test, feature = "test-support"))]
                    attach_gate,
                )
            });
        if let Err(error) = spawned {
            crate::slog_warn!(
                "config watch for {} could not start: {}",
                file.display(),
                error
            );
        }
        Self {
            file,
            shutdown,
            #[cfg(any(test, feature = "test-support"))]
            attached,
        }
    }

    pub fn file(&self) -> &Path {
        &self.file
    }
}

impl Drop for ConfigFileWatch {
    fn drop(&mut self) {
        self.shutdown.store(true, Ordering::Release);
    }
}

const CONFIG_WATCH_POLL: Duration = Duration::from_millis(200);
const CONFIG_WATCH_PENDING_EVENTS: usize = 16;
// Ancestor replacement (for example ~/.config becoming a symlink) may send no
// event to the watched folder, so discovering it can take up to two seconds.
// Avoid walking every config's ancestors on each attachment-maintenance tick.
const CONFIG_TARGET_RECHECK: Duration = Duration::from_secs(2);

fn config_watch_event_channel() -> (
    crate::watcher_filter::RawEventSender,
    crate::watcher_filter::RawEventReceiver,
) {
    crate::watcher_filter::raw_inbox::raw_event_channel_with_capacity(CONFIG_WATCH_PENDING_EVENTS)
}

/// The watcher a config-file watch keeps on one directory at a time. macOS
/// and Windows use AFT's own backends; notify's Windows watcher can leave a
/// read re-armed on a closed handle when a watch stops (see the Windows
/// `DirectoryWatcher`).
#[cfg(any(target_os = "macos", windows))]
pub(crate) type ConfigDirectoryWatcher = crate::watcher_backend::DirectoryWatcher;
#[cfg(not(any(target_os = "macos", windows)))]
pub(crate) type ConfigDirectoryWatcher = notify::RecommendedWatcher;

pub(crate) fn new_config_directory_watcher(
    tx: crate::watcher_filter::RawEventSender,
    counters: Arc<crate::context::WatcherCounters>,
) -> notify::Result<ConfigDirectoryWatcher> {
    let tx = tx.filtered(|event| {
        use notify::event::{AccessKind, AccessMode};

        // A reload can itself open the config file. Do not let reads wake the
        // consumer, but preserve writes and loss notices from the backend.
        event.as_ref().map_or(true, |event| {
            event.need_rescan()
                || !matches!(event.kind, notify::EventKind::Access(kind)
                    if kind != AccessKind::Close(AccessMode::Write))
        })
    });
    #[cfg(any(target_os = "macos", windows))]
    {
        Ok(ConfigDirectoryWatcher::new(tx, counters))
    }
    #[cfg(not(any(target_os = "macos", windows)))]
    {
        let _ = counters;
        notify::recommended_watcher(move |event| {
            let _ = tx.send(event);
        })
    }
}

fn config_path_is_symlink(file: &Path) -> bool {
    file.ancestors().any(|path| {
        std::fs::symlink_metadata(path).is_ok_and(|metadata| metadata.file_type().is_symlink())
    })
}

fn attach_config_directory(
    watcher: &mut ConfigDirectoryWatcher,
    attachment: &mut DirAttachment,
) -> (bool, bool) {
    use notify::RecursiveMode;
    #[cfg(not(any(target_os = "macos", windows)))]
    use notify::Watcher;

    let mut attempted = false;
    let check_file = attachment.attach(&mut |op| match op {
        WatchOp::Watch(path) => {
            attempted = true;
            watcher
                .watch(path, RecursiveMode::NonRecursive)
                .map_err(|error| error.to_string())
        }
        WatchOp::Unwatch(path) => {
            let _ = watcher.unwatch(path);
            Ok(())
        }
    });
    // Target discovery also needs refreshing after an ancestor attachment or a
    // failed watch attempt, even when the config's own directory was not armed.
    (check_file, attempted)
}

fn recheck_config_target(
    next_check: &mut Instant,
    now: Instant,
    immediate: bool,
    refresh: impl FnOnce(bool) -> bool,
) -> bool {
    let poll_content = now >= *next_check;
    if !immediate && !poll_content {
        return false;
    }
    if poll_content {
        *next_check = now + CONFIG_TARGET_RECHECK;
    }
    refresh(poll_content)
}

#[derive(PartialEq, Eq)]
struct ConfigFileFingerprint {
    size: u64,
    modified: Option<std::time::SystemTime>,
    hash: u64,
}

fn config_file_fingerprint(file: &Path) -> Result<ConfigFileFingerprint, std::io::ErrorKind> {
    use std::hash::{Hash, Hasher};
    use std::io::Read;

    let read = || -> std::io::Result<ConfigFileFingerprint> {
        let file = crate::config::open_config_file(file)?;
        let metadata = file.metadata()?;
        let mut bytes = Vec::new();
        file.take(CONFIG_READ_LIMIT as u64)
            .read_to_end(&mut bytes)?;
        let mut hash = std::collections::hash_map::DefaultHasher::new();
        bytes.hash(&mut hash);
        Ok(ConfigFileFingerprint {
            size: metadata.len(),
            modified: metadata.modified().ok(),
            hash: hash.finish(),
        })
    };
    read().map_err(|error| error.kind())
}

struct ConfigTargetWatch {
    file: PathBuf,
    // Native directory watchers replace their single attachment on watch(),
    // so a target in another physical folder needs its own watcher. Targets in
    // the link's canonical folder share its watch but retain their actual name.
    watcher: Option<ConfigDirectoryWatcher>,
    attachment: DirAttachment,
    fingerprint: Option<Result<ConfigFileFingerprint, std::io::ErrorKind>>,
}

impl ConfigTargetWatch {
    fn poll_if_unattached(&mut self, selected: &Path) -> bool {
        if self.attachment.watched() == self.file.parent() && self.attachment.dir.is_dir() {
            self.fingerprint = None;
            return false;
        }
        // Only an unwatchable symlink target is polled. Ordinary configs and
        // attached targets remain event-driven, even when many roots are bound.
        let fingerprint = config_file_fingerprint(selected);
        let changed = self.fingerprint.as_ref() != Some(&fingerprint);
        self.fingerprint = Some(fingerprint);
        changed
    }
}

fn config_directories_match(first: &Path, second: &Path) -> bool {
    match (std::fs::canonicalize(first), std::fs::canonicalize(second)) {
        (Ok(first), Ok(second)) => first == second,
        _ => false,
    }
}

fn refresh_config_target_watch(
    file: &Path,
    target: &mut Option<ConfigTargetWatch>,
    link_attachment: &DirAttachment,
    tx: &crate::watcher_filter::RawEventSender,
    counters: &Arc<crate::context::WatcherCounters>,
    poll_content: bool,
) -> bool {
    let mut changed = false;
    if !config_path_is_symlink(file) {
        return target.take().is_some();
    }
    if let Ok(resolved) = std::fs::canonicalize(file) {
        if target.as_ref().is_none_or(|target| target.file != resolved) {
            let Some(parent) = resolved.parent() else {
                return changed;
            };
            *target = Some(ConfigTargetWatch {
                attachment: DirAttachment::new(parent.to_path_buf()),
                file: resolved,
                watcher: None,
                fingerprint: None,
            });
            changed = true;
        }
    }
    // Keep the last target directory watched while the link is dangling: its
    // next create/rename event is how an atomic save or missing file recovers.
    let Some(target) = target else {
        return changed;
    };
    if file
        .parent()
        .is_some_and(|parent| config_directories_match(parent, &target.attachment.dir))
    {
        // An ancestor alias such as /var -> /private/var does not need another
        // native watch. Keep the target path for same-folder file symlinks whose
        // actual filename differs from the configured filename.
        if target.watcher.take().is_some() {
            target.attachment = DirAttachment::new(target.attachment.dir.clone());
        }
        if poll_content {
            let covered = !link_attachment.stale
                && link_attachment.watched().is_some_and(|watched| {
                    config_directories_match(watched, &target.attachment.dir)
                });
            if covered {
                target.fingerprint = None;
            } else {
                changed |= target.poll_if_unattached(file);
            }
        }
        return changed;
    }
    if target.watcher.is_none() {
        target.watcher = new_config_directory_watcher(tx.clone(), Arc::clone(counters)).ok();
    }
    if let Some(watcher) = target.watcher.as_mut() {
        let (check_file, _) = attach_config_directory(watcher, &mut target.attachment);
        changed |= check_file;
    }
    if poll_content {
        changed |= target.poll_if_unattached(file);
    }
    changed
}

fn run_config_file_watch(
    file: PathBuf,
    on_change: Arc<dyn Fn() + Send + Sync>,
    shutdown: Arc<AtomicBool>,
    counters: Arc<crate::context::WatcherCounters>,
    catch_up: Option<Box<dyn FnOnce() + Send>>,
    #[cfg(any(test, feature = "test-support"))] attached: Arc<(
        std::sync::Mutex<bool>,
        std::sync::Condvar,
    )>,
    #[cfg(any(test, feature = "test-support"))] attach_gate: Option<
        Arc<(std::sync::Mutex<bool>, std::sync::Condvar)>,
    >,
) {
    let Some(dir) = file.parent().map(Path::to_path_buf) else {
        return;
    };
    #[cfg(any(test, feature = "test-support"))]
    if let Some(gate) = attach_gate {
        let (open, _) = gate
            .1
            .wait_timeout_while(gate.0.lock().unwrap(), Duration::from_secs(10), |open| {
                !*open
            })
            .unwrap();
        assert!(
            *open,
            "config watch attachment gate was not released for {}",
            file.display()
        );
    }
    let (tx, rx) = config_watch_event_channel();
    let mut watcher = match new_config_directory_watcher(tx.clone(), Arc::clone(&counters)) {
        Ok(watcher) => watcher,
        Err(error) => {
            crate::slog_warn!("config watch for {} failed: {}", file.display(), error);
            return;
        }
    };
    let mut attachment = DirAttachment::new(dir.clone());
    attach_config_directory(&mut watcher, &mut attachment);
    let mut target = None;
    if refresh_config_target_watch(&file, &mut target, &attachment, &tx, &counters, true) {
        on_change();
    }
    if let Some(check) = catch_up {
        // A watch cannot report edits made before native registration. The
        // attachment check compares the current file with the applied text.
        if !shutdown.load(Ordering::Acquire) {
            check();
        }
    }
    let mut next_target_check = Instant::now() + CONFIG_TARGET_RECHECK;
    #[cfg(any(test, feature = "test-support"))]
    let notify_attached = |attachment: &DirAttachment| {
        // On macOS, watch() returns after the FSEvents stream-start handshake;
        // other backends likewise register their directory before returning.
        if attachment.watched() == Some(dir.as_path()) {
            *attached.0.lock().unwrap() = true;
            attached.1.notify_all();
        }
    };
    #[cfg(any(test, feature = "test-support"))]
    notify_attached(&attachment);

    while !shutdown.load(Ordering::Acquire) {
        let Some(mut refresh_target) = receive_config_watch_change(
            &rx,
            &file,
            &mut attachment,
            target.as_mut(),
            on_change.as_ref(),
        ) else {
            return;
        };
        // On every event and every tick: the directory appeared, vanished or
        // was replaced. Move the watch, and check the file, which may have
        // changed together with its directory.
        let (check_file, attempted) = attach_config_directory(&mut watcher, &mut attachment);
        if check_file {
            on_change();
        }
        refresh_target |= attempted;
        if recheck_config_target(
            &mut next_target_check,
            Instant::now(),
            refresh_target,
            |poll_content| {
                refresh_config_target_watch(
                    &file,
                    &mut target,
                    &attachment,
                    &tx,
                    &counters,
                    poll_content,
                )
            },
        ) {
            on_change();
        }
        #[cfg(any(test, feature = "test-support"))]
        notify_attached(&attachment);
    }
}

fn receive_config_watch_change(
    rx: &crate::watcher_filter::RawEventReceiver,
    file: &Path,
    attachment: &mut DirAttachment,
    target: Option<&mut ConfigTargetWatch>,
    on_change: &dyn Fn(),
) -> Option<bool> {
    let received = rx.recv_timeout(CONFIG_WATCH_POLL);
    // The full inbox dropped paths. Reload the latest on-disk file and
    // reattach both directories in case a dropped event replaced one of them.
    match (rx.take_overflow(), received) {
        (true, _) | (_, Ok(Err(_))) => {
            attachment.force_reattach();
            if let Some(target) = target {
                target.attachment.force_reattach();
            }
            on_change();
            Some(true)
        }
        (false, Ok(Ok(event))) => {
            let mut refresh_target = handle_config_watch_event(file, &event, attachment, on_change);
            if let Some(target) = target {
                refresh_target |= handle_config_watch_event(
                    &target.file,
                    &event,
                    &mut target.attachment,
                    on_change,
                );
            }
            Some(refresh_target)
        }
        (false, Err(mpsc::RecvTimeoutError::Timeout)) => Some(false),
        (false, Err(mpsc::RecvTimeoutError::Disconnected)) => None,
    }
}

fn handle_config_watch_event(
    file: &Path,
    event: &notify::Event,
    attachment: &mut DirAttachment,
    on_change: &dyn Fn(),
) -> bool {
    let Some(dir) = file.parent() else {
        return false;
    };
    // Backends may report the resolved spelling of the directory (macOS
    // `/private/var` for `/var`), so compare both.
    let resolved_dir = std::fs::canonicalize(dir).ok();
    let is_dir = |candidate: &Path| candidate == dir || resolved_dir.as_deref() == Some(candidate);
    let relevant = event.need_rescan()
        || event.paths.is_empty()
        || event.paths.iter().any(|path| {
            (path.parent().is_some_and(is_dir)
                && (path.file_name() == file.file_name()
                    || (is_config_file_name(file) && is_config_file_name(path))))
                || is_dir(path)
        });
    // FSEvents drop sentinels name the watched root even when it has not
    // changed. Re-reading our state is required; restarting the stream is not.
    // Only directory lifetime events need the inode-reuse safeguard. Identity
    // checks on every tick still catch replacements after lost events.
    let directory_lifetime_changed = !event.need_rescan()
        && matches!(
            event.kind,
            notify::EventKind::Create(_)
                | notify::EventKind::Remove(_)
                | notify::EventKind::Modify(notify::event::ModifyKind::Name(_))
        );
    let mut reattach = false;
    if let Some(watched) = attachment.watched().filter(|_| directory_lifetime_changed) {
        let resolved_watched = std::fs::canonicalize(watched).ok();
        if event
            .paths
            .iter()
            .any(|path| path == watched || resolved_watched.as_deref() == Some(path.as_path()))
        {
            attachment.force_reattach();
            reattach = true;
        }
    }
    if relevant {
        on_change();
    }
    relevant || reattach
}

/// A watch request made by [`DirAttachment`].
pub(crate) enum WatchOp<'a> {
    Watch(&'a Path),
    Unwatch(&'a Path),
}

/// Which directory a config file watch is attached to: the file's own
/// directory, or its parent while that directory does not exist, together
/// with the directory's identity when it was attached. Backends that watch
/// by inode keep following a directory that was renamed aside, so a
/// directory replaced under the same name must be attached again.
pub(crate) struct DirAttachment {
    dir: PathBuf,
    watching: Option<(PathBuf, Option<DirIdentity>)>,
    /// Set by [`Self::force_reattach`]; the next attach re-watches.
    stale: bool,
}

impl DirAttachment {
    pub(crate) fn new(dir: PathBuf) -> Self {
        Self {
            dir,
            watching: None,
            stale: false,
        }
    }

    /// The directory currently watched, if any.
    pub(crate) fn watched(&self) -> Option<&Path> {
        self.watching.as_ref().map(|(path, _)| path.as_path())
    }

    /// Make the next [`Self::attach`] watch again even if the directory's
    /// identity looks unchanged. Used when a lifetime event names the watched
    /// directory itself or the backend reports an error: a directory deleted
    /// and recreated can get the same inode back (ext4 reuses them), which
    /// the identity check alone would miss.
    pub(crate) fn force_reattach(&mut self) {
        self.stale = true;
    }

    /// Attach, move or re-attach the watch as the directories on disk
    /// require. Returns true when it (re)attached to the file's own directory,
    /// so the caller should check the file.
    pub(crate) fn attach(&mut self, op: &mut dyn FnMut(WatchOp<'_>) -> Result<(), String>) -> bool {
        let target = if self.dir.is_dir() {
            self.dir.clone()
        } else {
            match self.dir.parent().filter(|parent| parent.is_dir()) {
                Some(parent) => parent.to_path_buf(),
                None => return false,
            }
        };
        let identity = dir_identity(&target);
        if !self.stale
            && self
                .watching
                .as_ref()
                .is_some_and(|(path, seen)| *path == target && *seen == identity)
        {
            return false;
        }
        self.stale = false;
        if let Some((previous, _)) = self.watching.take() {
            let _ = op(WatchOp::Unwatch(&previous));
        }
        match op(WatchOp::Watch(&target)) {
            Ok(()) => {
                // The directory may have been replaced between the identity
                // read and the watch; the next tick then attaches again.
                if dir_identity(&target) != identity {
                    let _ = op(WatchOp::Unwatch(&target));
                    return false;
                }
                let moved_to_dir = target == self.dir;
                self.watching = Some((target, identity));
                moved_to_dir
            }
            Err(error) => {
                crate::slog_warn!("config watch on {} failed: {}", target.display(), error);
                false
            }
        }
    }
}

use crate::dir_identity::{dir_identity, DirIdentity};

/// Process-level watch on the user config file for the daemon. On a change it
/// asks every live root to reload; roots that are not bound pick the edit up
/// at their next bind instead.
pub fn start_process_user_config_watch(
    path: PathBuf,
    on_change: impl Fn() + Send + Sync + 'static,
) -> ConfigFileWatch {
    set_process_user_config_path(path.clone());
    ConfigFileWatch::start_with_catch_up(path, Arc::new(on_change))
}

/// Ask each root to re-read its config files once the debounce has passed.
pub fn request_reload_for_roots(roots: &[Arc<AppContext>]) {
    for ctx in roots {
        ctx.config_live().signal.request();
    }
}

#[cfg(feature = "test-support")]
pub(crate) fn staged_sources_empty_for_test() -> bool {
    STAGED_SOURCES.with(|slot| slot.borrow().is_none())
}

#[cfg(test)]
#[path = "config_live_tests.rs"]
pub(crate) mod tests;

#[cfg(test)]
mod lsp_install_settings_tests {
    use super::*;

    #[test]
    fn installer_updates_are_live_but_server_disablement_is_deferred() {
        let published = Config::default();
        let candidate = Config {
            lsp_auto_install: false,
            lsp_grace_days: 14,
            lsp_versions: [("typescript".into(), "5.9.3".into())].into(),
            lsp_install_disabled: ["typescript".into()].into(),
            disabled_lsp: ["typescript".into()].into(),
            ..published.clone()
        };
        let live = apply_live_config(&published, &candidate, &published);

        assert_eq!(
            live.applied,
            ["lsp.auto_install", "lsp.grace_days", "lsp.versions"]
        );
        assert_eq!(live.deferred, ["lsp.disabled"]);
        assert!(!live.next.lsp_auto_install);
        assert_eq!(live.next.lsp_grace_days, 14);
        assert_eq!(live.next.lsp_versions, candidate.lsp_versions);
        assert_eq!(
            live.next.lsp_install_disabled,
            candidate.lsp_install_disabled
        );
        assert!(live.next.disabled_lsp.is_empty());
        assert!(live.should_publish(&published));
    }

    #[test]
    fn raw_disabled_change_publishes_even_with_no_reported_key() {
        let published = Config {
            // Selecting ty already disables Pyright for language-server selection.
            experimental_lsp_ty: true,
            disabled_lsp: ["python".into()].into(),
            ..Config::default()
        };
        let candidate = Config {
            lsp_install_disabled: ["python".into()].into(),
            ..published.clone()
        };
        let live = apply_live_config(&published, &candidate, &published);

        assert!(live.applied.is_empty());
        assert!(live.deferred.is_empty());
        assert_eq!(
            live.next.lsp_install_disabled,
            candidate.lsp_install_disabled
        );
        assert!(live.should_publish(&published));
        assert!(!apply_live_config(&candidate, &candidate, &published).should_publish(&candidate));
    }
}

#[cfg(any(test, feature = "test-support"))]
pub(crate) mod test_config_file {
    pub fn write(path: &std::path::Path, text: &str) {
        std::fs::create_dir_all(path.parent().expect("parent")).expect("config dir");
        std::fs::write(path, text).expect("write config");
    }
}
