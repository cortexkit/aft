use std::collections::{BTreeMap, HashMap};
use std::ffi::OsString;
use std::path::{Path, PathBuf};

use aft_engine::bash_permissions::host_lane_analyzer::{
    analyze_for_project, Analysis, ManagedPathBackend, ProjectInputs,
};
use aft_engine::config_live::TierSource;

use super::{AppContext, BashParams, Response};
use crate::agent_child_env::HostPathEntries;
use crate::bash_background::BashShell;
use crate::config_resolve::{ConfigMode, ConfigTier};
use crate::sandbox_spawn::sandbox_escape::{self, EscapePayload};
use crate::sandbox_spawn::{self, AuthenticatedPrincipal, ProviderApprovalSnapshot};
use aft_engine::db::program_grants;

pub(super) type ProviderPreflight = (
    Option<String>,
    Option<std::sync::Arc<crate::shell_env_provider::PreflightLayout>>,
);

/// The prepared child environment, and whether every name the agent could
/// choose is known to be inert, so the command may run from the project's
/// list without a card.
pub(super) struct Prepared {
    pub snapshot: ProviderApprovalSnapshot,
    list_environment: bool,
    managed_path: HostPathEntries,
    backend: Option<ManagedPathBackend>,
}

impl Prepared {
    fn needs_analysis_image(&self) -> bool {
        !self.managed_path.is_empty() && self.backend.is_some()
    }
}

fn managed_path_backend() -> Option<ManagedPathBackend> {
    #[cfg(test)]
    if let Some(backend) = TEST_BACKEND.with(std::cell::Cell::get) {
        return backend;
    }
    crate::cli::sandbox_launch::managed_path_backend()
}

#[cfg(test)]
thread_local! {
    static TEST_BACKEND: std::cell::Cell<Option<Option<ManagedPathBackend>>> = const { std::cell::Cell::new(None) };
}

#[cfg(test)]
pub(super) fn with_managed_path_backend<T>(
    backend: Option<ManagedPathBackend>,
    run: impl FnOnce() -> T,
) -> T {
    struct Reset(Option<Option<ManagedPathBackend>>);
    impl Drop for Reset {
        fn drop(&mut self) {
            TEST_BACKEND.with(|current| current.set(self.0));
        }
    }
    let _reset = Reset(TEST_BACKEND.with(|current| current.replace(Some(backend))));
    run()
}

pub(super) fn prepare_environment(
    ctx: &AppContext,
    cwd: &Path,
    storage: &Path,
    input: &HashMap<String, String>,
    worker: bool,
    host_preflight: impl FnOnce(&AppContext, &Path, &mut HashMap<String, String>) -> ProviderPreflight,
) -> Result<Prepared, String> {
    let mut overrides = input.clone();
    let (failure, preflight_layout) = host_preflight(ctx, cwd, &mut overrides);
    let list_environment = agent_names_are_inert(input, &overrides);
    let managed_path =
        HostPathEntries::inject(ctx.config().as_ref(), storage, worker, &mut overrides)?;
    let backend = (!managed_path.is_empty())
        .then(managed_path_backend)
        .flatten();
    Ok(Prepared {
        snapshot: ProviderApprovalSnapshot {
            input: input.clone(),
            environment: sandbox_spawn::approved_payload_environment(
                &overrides,
                &std::env::temp_dir(),
            ),
            failure,
            preflight_layout,
        },
        list_environment,
        managed_path,
        backend,
    })
}

/// Whether the per-call `env` map and the names the environment provider set
/// or changed are all known to be inert. The agent chooses both: the map
/// directly, and the provider's output through `.mise.toml` or `.envrc`. A
/// denylist keeps missing runtime names that load code from a path the agent
/// picks (`PYTHONPYCACHEPREFIX`, `GEM_PATH`, `JAVA_HOME`), so a list launch,
/// which shows no card, accepts only the inert names. The provider may also
/// set `PATH`: the analyzer checks every PATH folder against the write
/// bounds. Locale names are accepted because the analyzer refuses an unsafe
/// locale value. Any other name means the person approves the command on
/// the card, with today's environment handling.
fn agent_names_are_inert(
    input: &HashMap<String, String>,
    provided: &HashMap<String, String>,
) -> bool {
    let inert = |name: &str| {
        aft_base::bash_env::is_inert_shell_env_name(name, true)
            || name == "LANG"
            || name.starts_with("LC_")
    };
    input.keys().all(|name| inert(name))
        && provided
            .iter()
            .filter(|(name, value)| input.get(*name) != Some(value))
            .all(|(name, _)| name == "PATH" || inert(name))
}

pub(super) struct Escape<'a> {
    pub ctx: &'a AppContext,
    pub principal: &'a AuthenticatedPrincipal,
    pub root: &'a Path,
    pub storage: &'a Path,
    pub task_storage: &'a Path,
    pub shell: BashShell,
    pub shell_spelling: &'a Path,
    pub shell_path: &'a Path,
    pub cwd: &'a Path,
    pub command: &'a str,
    pub session: &'a str,
}

impl Escape<'_> {
    pub(super) fn mint_match(
        &self,
        prepared: &Prepared,
        request_id: &str,
        params: &BashParams,
    ) -> Result<Option<String>, Response> {
        let escalation_error =
            |error| Response::error(request_id, "sandbox_escalation_denied", error);
        let gate = self.ctx.grant_revoke_gate();
        if !cfg!(any(target_os = "macos", target_os = "linux"))
            || !prepared.list_environment
            || !gate.running()
            || !self.can_analyze()
        {
            return Ok(None);
        }
        let Some(db) = self.ctx.db() else {
            return Ok(None);
        };
        let mut payload = EscapePayload::prepare(
            self.task_storage,
            self.session,
            &prepared.snapshot.environment,
        )
        .map_err(escalation_error)?;
        if prepared.needs_analysis_image() && payload.retain_image_for_analysis().is_err() {
            return Ok(None);
        }
        let Some(known_roots) = bound_roots(self.ctx) else {
            return Ok(None);
        };
        let mut waited = false;
        let mut checked_programs = None;
        loop {
            let Ok(conn) = db.lock() else {
                return Ok(None);
            };
            if !program_grants::writable_store(&conn).unwrap_or(false) {
                return Ok(None);
            }
            let Some(analysis) = self.analyze(&conn, &payload, prepared, &known_roots) else {
                return Ok(None);
            };
            let programs = analysis.programs.iter().cloned().collect::<Vec<_>>();
            if !program_grants::covers(&conn, self.root, &programs, |root| {
                sandbox_escape::is_registered_worktree_of(root, self.root)
            })
            .unwrap_or(false)
            {
                return Ok(None);
            }
            if gate.programs_ready() {
                if checked_programs.is_none() {
                    // File access policy can read the same database. Do not
                    // hold the program-grant lock while checking it; verify
                    // coverage again on the next pass before binding.
                    drop(conn);
                    if !self.check_list_arguments(
                        request_id,
                        params,
                        payload.environment(),
                        &analysis,
                    )? {
                        return Ok(None);
                    }
                    checked_programs = Some(analysis.programs);
                    continue;
                }
                if checked_programs.as_ref() != Some(&analysis.programs) {
                    return Ok(None);
                }
                // Revoke and the binding use the same owning connection. This
                // one launch remains authorized if a revoke commits afterwards.
                return payload
                    .mint_list_match(
                        self.ctx,
                        self.principal,
                        self.command.as_bytes(),
                        self.root,
                        self.cwd,
                        self.shell_path,
                        analysis,
                    )
                    .map(Some)
                    .map_err(escalation_error);
            }
            drop(conn);
            if waited
                || !gate
                    .wait_for_drain(aft_base::bounded_io::current().map(|budget| budget.deadline))
            {
                return Ok(None);
            }
            waited = true;
            checked_programs = None;
            // The drain can revoke either the covering programs or filesystem
            // grants used by analysis. Recheck both before binding this layout.
        }
    }

    fn check_list_arguments(
        &self,
        request_id: &str,
        params: &BashParams,
        environment: &BTreeMap<OsString, OsString>,
        analysis: &Analysis,
    ) -> Result<bool, Response> {
        use crate::bash_permissions::{scan, PermissionKind};

        let names = environment
            .keys()
            .filter_map(|name| name.to_str().map(str::to_owned))
            .collect();
        let (mut asks, omitted, unknown) = scan::capture_list_argument_targets(
            || {
                scan::scan_with_cwd_for_session_and_launch_env(
                    self.command,
                    self.ctx,
                    self.cwd,
                    self.session,
                    Some(&names),
                    true,
                    false,
                    false,
                )
            },
            self.root,
            |path| {
                // A wrapper's executable is already covered by the list. Its
                // path still goes through the protected-file check below.
                analysis.programs.contains(path)
                    || self
                        .ctx
                        .bash_background()
                        .is_session_owned_artifact_path(self.session, path)
            },
        );
        self.ctx
            .check_shell_escape_targets(request_id, &asks, &omitted)?;
        let unreadable = asks.iter().any(|ask| {
            ask.unreadable || ask.reason.as_deref() == Some(scan::UNKNOWN_CWD_PERMISSION_REASON)
        });
        asks.retain(|ask| ask.kind == PermissionKind::ExternalDirectory);
        self.ctx
            .filter_bash_outside_asks(request_id, &mut asks, true)?;
        // An outside path discovered only for saved programs needs a Run once
        // card, not a second shell permission prompt. Policy refusals above
        // still stop the launch before a card can be filed.
        Ok(!unknown
            && !unreadable
            && super::permissions_granted_cover(&asks, &params.permissions_granted))
    }

    pub(super) fn file_card(
        &self,
        request_id: &str,
        params: &BashParams,
        prepared: Prepared,
    ) -> Response {
        let grant_id = match self.mint_card(&prepared) {
            Ok(id) => id,
            Err(error) => return Response::error(request_id, "sandbox_escalation_denied", error),
        };
        if sandbox_escape::retain_host_escalation_for_escape(self.ctx, &grant_id).is_err() {
            return Response::error(
                request_id,
                sandbox_escape::UNAVAILABLE_CODE,
                sandbox_escape::UNAVAILABLE,
            );
        }
        sandbox_spawn::save_provider_approval(self.ctx, &grant_id, prepared.snapshot);
        let plan = sandbox_escape::EscapePlan {
            grant_id,
            command: params.command.clone(),
            cwd: self.cwd.to_path_buf(),
            shell: self.shell_path.to_path_buf(),
            escapes_level: sandbox_spawn::effective_sandbox_mode(self.ctx, self.principal),
            background: params.background || params.pty,
            reason: params
                .escape_sandbox
                .clone()
                .expect("only a fresh escape files a card"),
        };
        Response::error_with_data(
            request_id,
            sandbox_escape::REQUIRED_CODE,
            sandbox_escape::APPROVAL_REQUIRED,
            serde_json::json!({"sandbox_escape": plan}),
        )
    }

    fn mint_card(&self, prepared: &Prepared) -> Result<String, String> {
        let new_payload = || {
            EscapePayload::prepare(
                self.task_storage,
                self.session,
                &prepared.snapshot.environment,
            )
        };
        let mut payload = new_payload()?;
        let temporary_image = prepared.needs_analysis_image();
        let analysis = (|| {
            if temporary_image {
                payload.retain_image_for_analysis().ok()?;
            }
            let known_roots = bound_roots(self.ctx)?;
            let db = self.ctx.db()?;
            let conn = db.lock().ok()?;
            self.analyze(&conn, &payload, prepared, &known_roots)
        })();
        if temporary_image {
            // A launch already covered by saved approvals keeps its analyzed
            // image. A payload waiting on a one-time card must not hold one.
            drop(payload);
            payload = new_payload()?;
        }
        payload.mint_card(
            self.ctx,
            self.principal,
            self.command.as_bytes(),
            self.root,
            self.cwd,
            self.shell_path,
            analysis,
        )
    }

    /// Whether this launch may take the saved-program list route. Only bash
    /// commands are analyzed there; every other shell gets the Run once card.
    pub(super) fn can_analyze(&self) -> bool {
        self.shell == BashShell::Bash
            && self
                .ctx
                .config()
                .project_root
                .as_ref()
                .is_some_and(|root| root.canonicalize().is_ok_and(|root| root == self.root))
            && self
                .shell_spelling
                .canonicalize()
                .is_ok_and(|shell| shell == self.shell_path)
    }

    fn analyze(
        &self,
        conn: &rusqlite::Connection,
        payload: &EscapePayload,
        prepared: &Prepared,
        known_roots: &[PathBuf],
    ) -> Option<Analysis> {
        if !self.can_analyze() {
            return None;
        }
        let managed_path = if prepared.managed_path.is_empty() {
            None
        } else {
            Some((&prepared.managed_path, payload.task_io(), prepared.backend?))
        };
        analyze_project(self, conn, payload.environment(), known_roots, managed_path)
    }
}

/// Roots of every project bound in this process. Collected before the
/// database lock is taken: the snapshot holds each project's context, and
/// releasing the last reference to one runs its teardown. `None` when the
/// registry stays busy, so the command gets a card instead.
fn bound_roots(ctx: &AppContext) -> Option<Vec<PathBuf>> {
    let contexts = (0..64).find_map(|_| {
        let contexts = ctx.app().try_memory_contexts();
        if contexts.is_none() {
            std::thread::yield_now();
        }
        contexts
    })?;
    Some(contexts.into_iter().map(|(root, _)| root).collect())
}

fn analyze_project(
    escape: &Escape<'_>,
    conn: &rusqlite::Connection,
    env: &BTreeMap<OsString, OsString>,
    known_roots: &[PathBuf],
    managed_path: Option<(&HostPathEntries, &Path, ManagedPathBackend)>,
) -> Option<Analysis> {
    let ctx = escape.ctx;
    let sources = ctx.config_live().sources()?;
    let sources = [&sources.user, &sources.project];
    let tiers = sources
        .iter()
        .filter_map(|s| tier(s, s.text.clone()))
        .collect::<Vec<_>>();
    let mut current = Vec::new();
    for source in sources {
        let text = match source.path.as_ref().map(|path| {
            crate::config::open_config_file(path)
                .and_then(|file| crate::subc_config::read_bounded_config(file, 1024 * 1024))
        }) {
            Some(Ok(text)) => Some(text),
            Some(Err(error))
                if error.kind() == std::io::ErrorKind::NotFound && source.from_file =>
            {
                None
            }
            Some(Err(error)) if error.kind() == std::io::ErrorKind::NotFound => source.text.clone(),
            Some(Err(_)) => return None,
            None => source.text.clone(),
        };
        current.extend(tier(source, text));
    }
    let task_roots = [escape.task_storage.join("bash-tasks")];
    let daemon_connection = ctx.app().subc_connection_file();
    let config_mode = ConfigMode::from_daemon_connection(daemon_connection.as_deref());
    let analyze = |tiers| {
        analyze_for_project(
            escape.command,
            escape.shell,
            escape.shell_spelling,
            escape.cwd,
            env,
            ProjectInputs {
                project_root: escape.root,
                tiers,
                config_mode,
                storage_root: escape.storage,
                task_roots: &task_roots,
                known_roots,
                db: conn,
                managed_path,
            },
        )
        .ok()
    };
    let result = analyze(&current)?;
    // An on-disk change may not have reached every live session yet. Keep the
    // old authority bound as well until the active configuration catches up.
    if tiers
        .iter()
        .map(|t| (&t.tier, &t.doc))
        .ne(current.iter().map(|t| (&t.tier, &t.doc)))
        && analyze(&tiers)? != result
    {
        return None;
    }
    escape.can_analyze().then_some(result)
}

fn tier(source: &TierSource, doc: Option<String>) -> Option<ConfigTier> {
    Some(ConfigTier {
        tier: source.tier.into(),
        source: source
            .path
            .as_ref()
            .map_or_else(|| source.tier.into(), |p| p.to_string_lossy().into_owned()),
        doc: doc?,
    })
}
