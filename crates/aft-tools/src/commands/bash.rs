use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::Deserialize;
use serde_json::json;

use crate::bash_permissions::scan::ScanShell;
use crate::context::{AppContext, EscapeCardCover};
#[cfg(all(unix, test))]
use crate::protocol::ERROR_PERMISSION_REQUIRED;
use crate::protocol::{RawRequest, Response};

#[cfg(unix)]
mod host_lane;
mod network_shares;
mod program_input;
#[cfg(any(unix, windows))]
pub mod run_once_check;
mod settings_notices;
mod settings_watch;

// Foreground bash no longer has a 30s default kill cap. When `params.timeout`
// is `None`, the spawn path passes `None` through and the registry applies
// `DEFAULT_BG_TIMEOUT` (30 min) — same default as explicit `background: true`.
// The "agent should expect a 30s wait" UX is now enforced purely in the plugin
// layer's polling wait-window, decoupled from the task budget. See council
// decision in .alfonso/athena/council-aft-bash-timeout-design-5f25c3ee503ab303/
// for the full rationale.
const DEFAULT_PTY_ROWS: u16 = 24;
const DEFAULT_PTY_COLS: u16 = 80;
const MAX_PTY_ROWS: u16 = 60;
const MAX_PTY_COLS: u16 = 140;

#[derive(Debug, Deserialize)]
struct BashParams {
    command: String,
    #[serde(default)]
    sudo: Option<SudoFields>,
    #[serde(default)]
    timeout: Option<u64>,
    #[serde(default)]
    workdir: Option<PathBuf>,
    #[serde(default)]
    description: Option<String>,
    #[serde(default)]
    background: bool,
    #[serde(default)]
    wait: bool,
    #[serde(default)]
    pty: bool,
    #[serde(default)]
    pty_rows: Option<u16>,
    #[serde(default)]
    pty_cols: Option<u16>,
    #[serde(default = "default_notify_on_completion")]
    notify_on_completion: bool,
    #[serde(default = "default_compressed")]
    compressed: bool,
    #[serde(default)]
    escape_sandbox: Option<String>,
    #[serde(default)]
    shell: crate::bash_background::BashShell,
    #[serde(default)]
    permissions_granted: Vec<String>,
    #[serde(default)]
    permissions_requested: bool,
    #[serde(default)]
    env: HashMap<String, String>,
    /// Run the whole line on the remote runner this demand names.
    #[serde(default)]
    runon: Option<String>,
    /// With `runon`: files the runner copies back, relative to `workdir`.
    #[serde(default)]
    return_paths: Vec<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
#[cfg_attr(not(unix), allow(dead_code))]
struct SudoFields {
    purpose: String,
    expects: String,
    undoable: crate::local_secret::statement::Undoable,
}

/// The hard kill for a bash request: the caller's explicit `timeout`, or the
/// registry's default. Every session's blocking call gets the default
/// like every other call; its wait is capped by `bash.worker_wait_max_ms`
/// instead (see `bash_orchestrate::blocking_wait_cap_ms`), and its waits extend
/// the default kill while it keeps waiting.
fn hard_kill_for(params: &BashParams) -> crate::bash_background::HardKill {
    crate::bash_background::HardKill::from_timeout_ms(params.timeout)
}

pub fn handle(req: &RawRequest, ctx: &AppContext) -> Response {
    // The permission check below reads the command in the shell that runs it.
    let _same_shell = crate::bash_permissions::scan::same_shell_for_call();
    handle_with_preflight(
        req,
        ctx,
        #[cfg(unix)]
        crate::shell_env_provider::host_preflight,
    )
}

fn handle_with_preflight(
    req: &RawRequest,
    ctx: &AppContext,
    #[cfg(unix)] host_preflight: impl FnOnce(
        &AppContext,
        &Path,
        &mut HashMap<String, String>,
    ) -> host_lane::ProviderPreflight,
) -> Response {
    super::register_shell_handlers();
    let launch_started = std::time::Instant::now();
    let raw_params = req
        .params
        .get("params")
        .cloned()
        .unwrap_or_else(|| req.params.clone());
    if raw_params.get("sudo").is_some() && !crate::local_secret::setting::enabled(&ctx.config()) {
        let mut response = Response::error(
            &req.id,
            "invalid_request",
            "argument is absent from the served schema",
        );
        response.data["detail"] = serde_json::json!({"field": "sudo"});
        return response;
    }
    let mut params = match serde_json::from_value::<BashParams>(raw_params) {
        Ok(params) => params,
        Err(e) => {
            return Response::error(
                &req.id,
                "invalid_request",
                format!("bash: invalid params: {e}"),
            );
        }
    };
    // Refuse before permissions, the sudo route or a sandbox escape can start
    // anything, for every kind of session: agents share one user account, so
    // a `pkill` that matches too much ends other agents' programs. An explicit
    // `runon` job has its own machine and never falls back to this one.
    if params.runon.is_none() && !params.shell.is_powershell() && req.command != "powershell" {
        use crate::bash_permissions::unsafe_kill;
        if let Some(message) = unsafe_kill::Platform::host()
            .and_then(|platform| unsafe_kill::refusal(&params.command, platform))
        {
            return Response::error(&req.id, "unsafe_kill_refused", message);
        }
    }
    let _shell_call = crate::bash_background::shell_metadata::enter(
        crate::bash_background::shell_metadata::ShellCall {
            description: params.description.clone(),
            session: req.session().to_owned(),
            call_id: None,
            kind: if params.pty {
                "pty"
            } else if params.background {
                "background"
            } else {
                "foreground"
            }
            .into(),
        },
    );
    let secret_labels = crate::bash_background::secrets::labels(&params.command);
    let has_secrets = !secret_labels.is_empty();
    let sandbox_requirement =
        crate::sandbox_spawn::SandboxRequirement::for_command(&params.command);
    // Remote runs are resolved later, but whether `bash.env` travels with the
    // job depends only on the request, so decide it up front: a `runon` job
    // receives no configured value unless the user listed the name in
    // `bash.runon_env`, and it never receives a project value.
    let remote_requested = params.runon.is_some()
        || crate::bash_background::remote_for_legacy_command(
            &ctx.config(),
            &params.command,
            params.pty,
            params.shell.is_powershell(),
        )
        .is_some();
    let principal = crate::sandbox_spawn::current_authenticated_principal();
    let sandbox_mode = crate::sandbox_spawn::effective_sandbox_mode(ctx, &principal);
    let approved_escape = params
        .permissions_granted
        .iter()
        .any(|grant| grant.starts_with("esc_"));
    // An escape request does not change an ordinary unsandboxed command. Do
    // not reinterpret a resumed approval as an ordinary command, though.
    if sandbox_mode == crate::config::SandboxMode::Off
        && !remote_requested
        && (!req.worker_session() || crate::sandbox_spawn::worker_jail_active())
        && !approved_escape
    {
        params.escape_sandbox = None;
    }
    if let Some(response) = program_input::route(req, ctx, &params, remote_requested) {
        return response;
    }
    if !remote_requested {
        crate::agent_child_env::managed_chat::strip_override(&mut params.env);
    }
    // Keep one scope and upstream-agent snapshot for the ssh-agent and git-route
    // launch hand-off. Ineligible calls retain the existing environment path.
    let local_secret_call = crate::local_secret::eligibility::decide(
        &ctx.config(),
        remote_requested,
        params.pty,
        has_secrets,
    );
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    let has_program_door = !req.worker_session()
        && params.escape_sandbox.is_none()
        && !approved_escape
        && crate::local_secret::program_door::EligibleDoor::for_scoped_call(
            sandbox_mode,
            remote_requested,
            params.pty,
            has_secrets,
        )
        .is_some()
        && crate::local_secret::sudo_approval::verify_binary(req.session()).is_ok();
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    let has_program_door = false;
    if crate::local_secret::setting::enabled(&ctx.config()) {
        use crate::local_secret::sudo_shape::RouteContext;
        #[cfg(unix)]
        use crate::local_secret::sudo_shape::SudoRoute;
        let route = crate::local_secret::sudo_shape::route(
            &params.command,
            RouteContext {
                feature_on: true,
                has_sudo_fields: params.sudo.is_some(),
                has_program_door,
                runon: remote_requested,
                legacy_remote: false,
                pty: params.pty,
                background: params.background,
                unix: cfg!(unix),
                route_eligible: local_secret_call.eligible().is_some(),
                has_secret_placeholder: has_secrets,
                statement_command_bytes: 0,
                request_invalid: None,
                sudo_binary_trusted: true,
            },
        );
        match route {
            Err(refusal) => {
                let text = refusal.render_for(crate::local_secret::refusal::Program::Sudo);
                return Response::error(&req.id, refusal.code(), text);
            }
            #[cfg(unix)]
            Ok(SudoRoute::Managed(command)) => {
                return handle_sudo(
                    req,
                    ctx,
                    &params,
                    command,
                    local_secret_call
                        .eligible()
                        .expect("sudo routing requires verified scopes"),
                )
            }
            _ => {}
        }
    }
    if local_secret_call.eligible().is_some() {
        if let Err(refusal) = crate::local_secret::env_names::check_request(&params.env) {
            return Response::error(&req.id, refusal.code(), refusal.render());
        }
    }
    let _runon_timings =
        remote_requested.then(|| crate::bash_background::RunonTimingScope::start(launch_started));
    #[cfg(any(unix, windows))]
    let host_grant_id = params
        .permissions_granted
        .iter()
        .find(|grant| grant.starts_with("esc_"));
    let host_requested = params.escape_sandbox.is_some();
    #[cfg(unix)]
    let host_requested = host_requested || host_grant_id.is_some();
    if let Some(reason) = params.escape_sandbox.as_deref() {
        if let Some(refusal) =
            aft_engine::sandbox_spawn::sandbox_escape::validate_fields(&params.command, reason)
        {
            return Response::error(&req.id, refusal.code, refusal.message);
        }
    }
    if host_requested {
        if remote_requested {
            return Response::error(
                &req.id,
                aft_engine::sandbox_spawn::sandbox_escape::REFUSED_CODE,
                aft_engine::sandbox_spawn::sandbox_escape::LOCAL_ONLY,
            );
        }
        if req.worker_session() && !crate::sandbox_spawn::worker_jail_active() {
            return Response::error(
                &req.id,
                aft_engine::sandbox_spawn::sandbox_escape::REFUSED_CODE,
                aft_engine::sandbox_spawn::sandbox_escape::NO_CARD,
            );
        }
        if !cfg!(any(target_os = "macos", target_os = "linux", windows))
            || sandbox_mode == crate::config::SandboxMode::Off
        {
            return sandbox_escape_unavailable(&req.id);
        }
    }
    if has_secrets && remote_requested {
        return crate::bash_background::secrets::refusal(
            &req.id,
            &secret_labels,
            "secrets_remote_refused",
            crate::bash_background::secrets::REMOTE_REFUSED,
        );
    }
    if let Some(requirement) = sandbox_requirement {
        let tier = if host_requested {
            crate::sandbox_spawn::RequestedSandboxTier::Host
        } else {
            crate::sandbox_spawn::RequestedSandboxTier::Native
        };
        if let Err(message) =
            requirement.check_request(tier, cfg!(any(target_os = "macos", target_os = "linux")))
        {
            return crate::bash_background::secrets::refusal(
                &req.id,
                &secret_labels,
                requirement.refusal_code(),
                &message,
            );
        }
    }
    #[cfg(unix)]
    let secret_preflight = if has_secrets {
        match crate::bash_background::secrets::preflight(
            ctx,
            req.session(),
            params.pty,
            params.background,
            sandbox_requirement.expect("vault placeholders require a sandbox"),
        ) {
            Ok(preflight) => Some(preflight),
            Err(message) => {
                return crate::bash_background::secrets::refusal(
                    &req.id,
                    &secret_labels,
                    "secrets_sandbox_required",
                    &message,
                )
            }
        }
    } else {
        None
    };
    crate::bash_background::enter_runon_phase("request_environment");
    let project_trusted = project_env_trusted(ctx);
    let filter_registry = ctx.filter_registry();
    let remote_env_plan = if remote_requested {
        crate::commands::bash_remote_env::plan(ctx.config().as_ref())
    } else {
        crate::commands::bash_remote_env::RemoteEnvPlan::default()
    };
    // The agent's own per-call `env`, before configured values join it. A
    // head's Run once checks these values (see `run_once_check`); the user's
    // and the trusted project's configured values are theirs to set.
    let request_env = params.env.clone();
    let mut applied_env = Vec::new();
    // Every configured name, including one a remote job does receive: the
    // remote request drops them all from its shell environment, so a value is
    // sent only when `bash.runon_env` puts it in the request map explicitly.
    let configured_env_names = ctx
        .config()
        .bash
        .configured_env(true)
        .iter()
        .flat_map(|configured| configured.names.keys().cloned())
        .collect::<Vec<_>>();
    for configured in ctx.config().bash.configured_env(project_trusted) {
        let names = if remote_requested {
            crate::commands::bash_remote_env::forwarded_names(&remote_env_plan, &configured)
        } else {
            configured.names
        };
        // AFT's worker test-thread budget is written by `inject` below, which
        // keeps a value the request already carries; configured thread counts
        // must not reach it, and a value rejected at load could not apply
        // anyway. The disclosure still names them, so nothing is silent.
        let mut names = names
            .into_iter()
            .filter(|(key, _)| !crate::agent_child_env::is_worker_test_thread_env_name(key))
            .collect::<std::collections::BTreeMap<_, _>>();
        if local_secret_call.eligible().is_some() {
            crate::local_secret::env_names::retain_for_child(&mut names);
        }
        // The request map is the process-creation channel, with call-specific
        // values taking precedence over the configured stable defaults.
        for (key, value) in &names {
            params
                .env
                .entry(key.clone())
                .or_insert_with(|| value.clone());
        }
        applied_env.push(crate::config_resolve::ConfiguredBashEnv {
            names,
            tier: configured.tier,
        });
    }
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    crate::local_secret::program_door::note_environment(&request_env, &applied_env);
    if local_secret_call.eligible().is_some() {
        // Mask the daemon's upstream socket until exec-time injection replaces
        // it with the listener created for this call.
        params.env.insert("SSH_AUTH_SOCK".into(), String::new());
    }
    let disclosure = crate::commands::bash_remote_env::Disclosure::build(
        &applied_env,
        &ctx.config().bash.shadowed_project_env(project_trusted),
        &remote_env_plan,
    );
    if has_secrets && crate::bash_background::secrets::env_conflicts(&params.env) {
        return crate::bash_background::secrets::refusal(
            &req.id,
            &secret_labels,
            "secrets_env_conflict",
            crate::bash_background::secrets::ENV_CONFLICT,
        );
    }
    // The dedicated external route is defensive as well as convenient: callers
    // cannot accidentally execute Bash merely by omitting the selector.
    if req.command == "powershell" {
        params.shell = crate::bash_background::BashShell::Powershell;
    }

    // Reject before permissions, rewrites, or process creation. The worker
    // flag is resolved by the caller's session context, not command text.
    if req.worker_session()
        && !params.shell.is_powershell()
        && crate::bash_permissions::synthetic_load::is_synthetic_load(&params.command)
    {
        return Response::error(
            &req.id,
            "synthetic_load_refused",
            "synthetic CPU load is not allowed on shared machines, local or remote; prove the mechanism deterministically instead",
        );
    }

    if let Some(description) = params.description.as_deref() {
        log::debug!("bash description: {description}");
    }

    // `runon` sends the whole line to the remote runner. Every
    // reason that cannot happen is refused here, before any local work (even
    // resolving a local shell).
    crate::bash_background::enter_runon_phase("routing_validation");
    let mut remote = match params.runon.as_deref() {
        // Placeholder routing was decided before sandbox checks. A live config
        // change must not turn a locally admitted launch into a remote job.
        None if has_secrets => None,
        None => crate::bash_background::remote_for_legacy_command(
            &ctx.config(),
            &params.command,
            params.pty,
            params.shell.is_powershell(),
        ),
        Some(runon) => match crate::bash_background::remote_for_runon(
            &ctx.config(),
            runon,
            params.pty,
            params.shell.is_powershell(),
        ) {
            Ok(launch) => Some(launch),
            Err(message) => {
                return Response::error(
                    &req.id,
                    "remote_run_refused",
                    format!("runon refused: {message}"),
                );
            }
        },
    };

    if host_requested && remote.is_some() {
        return Response::error(
            &req.id,
            aft_engine::sandbox_spawn::sandbox_escape::REFUSED_CODE,
            aft_engine::sandbox_spawn::sandbox_escape::LOCAL_ONLY,
        );
    }
    if let Some(launch) = remote.as_mut() {
        // Submission counts only the session's saved grants: a worker's plan
        // grants were saved by its catalog fetch.
        if let Err(error) = launch
            .params
            .validate_siblings(ctx, &req.id, req.session(), &[])
        {
            return match error {
                crate::exec_remote::SiblingValidationError::Refused(message) => Response::error(
                    &req.id,
                    "remote_run_refused",
                    format!("runon refused: {message}"),
                ),
                crate::exec_remote::SiblingValidationError::Unavailable(response) => response,
            };
        }
        launch.configured_env_names = configured_env_names;
    }
    #[cfg(windows)]
    let (resolved_shell, pinned_shell) =
        if host_requested && crate::sandbox_spawn::sandbox_required(ctx) {
            use crate::sandbox_spawn::windows_host;
            if params.pty {
                return Response::error(
                    &req.id,
                    "sandbox_unavailable",
                    crate::sandbox_spawn::windows_mxc::INTERACTIVE_UNSUPPORTED,
                );
            }
            match host_grant_id {
                Some(id) => (
                    Ok(windows_host::pinned_shell(ctx, id, params.shell).unwrap_or_default()),
                    None,
                ),
                None => match windows_host::resolve_shell(params.shell) {
                    Some(shell) => (Ok(shell.path.clone()), Some(shell)),
                    None if params.shell.is_powershell() => (Err(String::new()), None),
                    None => {
                        return Response::error(
                            &req.id,
                            crate::sandbox_spawn::sandbox_escape::UNAVAILABLE_CODE,
                            crate::sandbox_spawn::windows_mxc::SHELL_MISSING,
                        )
                    }
                },
            }
        } else {
            (
                crate::bash_background::resolve_shell_path(params.pty, params.shell),
                None,
            )
        };
    #[cfg(not(windows))]
    let resolved_shell = crate::bash_background::resolve_shell_path(params.pty, params.shell);
    let shell_path = match resolved_shell {
        Ok(path) => path,
        // The only refusal here is a missing PowerShell. Rebuild its message so
        // it names the command tool by the name this request's host gave it.
        Err(_) if params.shell.is_powershell() => {
            return Response::error(
                &req.id,
                "powershell_not_installed",
                crate::bash_background::powershell_missing_message(req.host_tool_names().shell()),
            )
        }
        Err(message) => return Response::error(&req.id, "powershell_not_installed", message),
    };
    // NOTE (v0.30.1 prep, unblock-only): the previous two rejections
    // ("PTY mode requires background: true" and "ptyRows/ptyCols require
    // pty: true") have been removed so that:
    //   1. pty:true silently implies background:true (handled below by
    //      passing `params.background || params.pty` to bash_background::spawn)
    //   2. ptyRows/ptyCols are silently ignored when pty:false instead of
    //      rejecting agent calls that defensively include the params
    // Bounds validation (1..60 rows, 1..140 cols) still applies via
    // `validate_pty_dimensions` below.

    if params.wait && params.pty {
        return Response::error(
            &req.id,
            "invalid_request",
            "bash: wait:true cannot be used with pty:true because PTY sessions run in background",
        );
    }
    if params.wait && params.background {
        return Response::error(
            &req.id,
            "invalid_request",
            "bash: wait:true cannot be used with background:true",
        );
    }

    if let Err(message) = validate_pty_dimensions(params.pty_rows, params.pty_cols) {
        return Response::error(&req.id, "invalid_request", message);
    }

    if let Some(blocked) = blocked_env_var(&params.env) {
        return blocked_env_var_refusal(&req.id, blocked);
    }
    crate::shell_env_provider::clear_request_control(&mut params.env);

    if let Some(refusal) = crate::sandbox_spawn::unsupported_platform_sandbox_refusal(ctx) {
        return Response::error(
            &req.id,
            refusal
                .refusal_code()
                .expect("unsupported platform refusal has a code"),
            refusal
                .refusal_message()
                .expect("unsupported platform refusal has a message"),
        );
    }

    crate::bash_background::enter_runon_phase("workdir_return_paths");
    let requested_workdir = resolve_workdir(params.workdir.as_deref(), ctx);
    let shares = network_shares::Shell {
        principal: &principal,
        workdir: &requested_workdir,
        remote: remote_requested || remote.is_some(),
        host_requested: host_requested && crate::sandbox_spawn::sandbox_required(ctx),
    };
    let shares = match network_shares::check(ctx, req, &params, &shares) {
        Ok(shares) => shares,
        Err(response) => return response,
    };
    // Diagnose a missing working folder before checking where the runner's
    // output files would be copied back.
    if params.runon.is_some()
        && requested_workdir
            .metadata()
            .is_err_and(|error| error.kind() == std::io::ErrorKind::NotFound)
    {
        return Response::error(
            &req.id,
            "remote_run_refused",
            format!(
                "runon refused: the working folder {} doesn't exist; the command did not run",
                requested_workdir.display()
            ),
        );
    }
    // A leading cd provides a base for interpreting relative paths, but the
    // shell must perform the cd to set PWD and OLDPWD itself.
    // Bash can search CDPATH for a relative cd operand; it may come from the
    // request, this process or a shell environment provider.
    let may_use_cdpath = params
        .env
        .get("CDPATH")
        .is_some_and(|value| !value.is_empty())
        || std::env::var_os("CDPATH").is_some_and(|value| !value.is_empty())
        || ctx.config().shell.env_provider.is_some();
    let inferred = if cfg!(unix)
        && !params.shell.is_powershell()
        && params.workdir.is_none()
        && !remote_requested
        && remote.is_none()
    {
        infer_cd_workdir(&params.command, &requested_workdir, may_use_cdpath)
    } else {
        None
    };
    let (analysis_command, analysis_workdir) = inferred.as_ref().map_or(
        (params.command.as_str(), requested_workdir.as_path()),
        |(rest, cwd)| (*rest, cwd.as_path()),
    );
    let execution_command = params.shell.command_text(&params.command);
    let mut remote = remote;
    if let Err(response) =
        attach_return_paths(&req.id, ctx, &params, &requested_workdir, &mut remote)
    {
        return response;
    }
    let duplicate_project_root = ctx
        .config()
        .project_root
        .clone()
        .unwrap_or_else(|| default_workdir(ctx));
    crate::bash_background::enter_runon_phase("permission_preflight");
    let requires_strict = crate::sandbox_spawn::principal_requires_strict(&principal);
    let local_trusted_shell = !remote_requested && remote.is_none() && !requires_strict;
    let scan_shell = if remote_requested || remote.is_some() {
        ScanShell::BuildServer
    } else if cfg!(windows) && crate::sandbox_spawn::native_sandbox_enforced(ctx, &principal) {
        ScanShell::WindowsSandbox
    } else {
        ScanShell::ThisComputer
    };
    if host_requested && requires_strict {
        return Response::error(
            &req.id,
            "sandbox_escalation_denied",
            "sandbox host escalation is unavailable to untrusted principals",
        );
    }
    if host_requested && crate::bash_background::worker_preset_active() {
        let bound_root = ctx
            .config()
            .project_root
            .clone()
            .unwrap_or_else(|| requested_workdir.clone());
        crate::agent_child_env::inject_worker_test_threads(&bound_root, &mut params.env);
    }

    let mut spawn_workdir = requested_workdir.clone();
    let mut host_escalation: Option<crate::sandbox_spawn::HostEscalationAttempt> = None;
    #[cfg(unix)]
    let mut host_provider_failure: Option<String> = None;
    #[cfg(not(unix))]
    let host_provider_failure: Option<String> = None;
    #[cfg(unix)]
    let mut list_scanner_checked = false;
    #[cfg(not(unix))]
    let list_scanner_checked = false;
    #[cfg(any(unix, windows))]
    if host_requested && crate::sandbox_spawn::sandbox_required(ctx) {
        let configured_root = ctx
            .config()
            .project_root
            .clone()
            .unwrap_or_else(|| default_workdir(ctx));
        let root = match std::fs::canonicalize(&configured_root) {
            Ok(root) => root,
            Err(error) => {
                return Response::error(
                    &req.id,
                    "sandbox_escalation_denied",
                    format!("failed to canonicalize sandbox escalation root: {error}"),
                );
            }
        };
        let cwd = match std::fs::canonicalize(&requested_workdir) {
            Ok(cwd) => cwd,
            Err(error) => {
                return Response::error(
                    &req.id,
                    "sandbox_escalation_denied",
                    format!("failed to canonicalize sandbox escalation cwd: {error}"),
                );
            }
        };
        #[cfg(unix)]
        let shell_spelling = &shell_path;
        #[cfg(unix)]
        let shell_path =
            std::fs::canonicalize(shell_spelling).unwrap_or_else(|_| shell_spelling.clone());
        #[cfg(windows)]
        let (cwd, shell_path) = (
            aft_engine::windows_path::normalize_windows_path(&cwd),
            shell_path.clone(),
        );
        #[cfg(windows)]
        let environment = {
            let child_storage =
                crate::bash_background::storage_dir(ctx.config().storage_dir.as_deref());
            match crate::sandbox_spawn::windows_host::prepare_environment(
                ctx,
                &params.env,
                &child_storage,
            ) {
                Ok(environment) => environment,
                Err(error) => {
                    return crate::bash_background::start_error::reply(
                        &req.id,
                        "child_environment_unavailable",
                        error,
                    )
                }
            }
        };
        let no_responder = crate::bash_permissions::no_shell_permission_responder();
        // Targets outside the project whose question the escape card answers.
        let mut card_cover = EscapeCardCover::default();
        #[cfg(unix)]
        let mut needs_card = false;
        if params.escape_sandbox.is_some() && (no_responder || host_grant_id.is_none()) {
            let check_arguments = host_grant_id.is_none() && !req.worker_session();
            let scanner_required = no_responder
                || params.permissions_requested
                || ctx.config().bash_permissions
                || params.shell.is_powershell();
            // Check protected paths and answer file-access questions before
            // either opening a card or matching saved programs. Without a
            // host responder, the escape decision replaces approval of
            // ordinary shell command patterns, not file-access checks.
            let scan = || {
                let mut asks = scanner_permission_asks(
                    &params,
                    ctx,
                    analysis_command,
                    analysis_workdir,
                    req.session(),
                    no_responder || check_arguments,
                    None,
                    crate::agent_child_env::bash_launch_locale_is_safe(None),
                    may_use_cdpath,
                    scan_shell,
                );
                // A scan run only to collect arguments must not introduce
                // ordinary shell asks on a route with those asks disabled.
                if !scanner_required {
                    asks.clear();
                }
                asks
            };
            let scanned = std::cell::RefCell::default();
            let scan_for_escape = || {
                if no_responder {
                    let (asks, targets) =
                        crate::bash_permissions::scan::capture_escape_targets(scan);
                    let others = [&targets.omitted[..], &targets.listed].concat();
                    ctx.check_shell_escape_targets(&req.id, &asks, &others)?;
                    scanned.replace(targets);
                    Ok(asks)
                } else {
                    Ok(scan())
                }
            };
            let project_root = ctx.config().project_root.clone();
            let powershell = params.shell.is_powershell().then_some((
                analysis_command,
                analysis_workdir,
                project_root.as_deref(),
            ));
            let (asks, arguments) = if check_arguments {
                run_once_check::capture(powershell, scan_for_escape)
            } else {
                (scan_for_escape(), Default::default())
            };
            let mut asks = match asks {
                Ok(asks) => asks,
                Err(response) => return response,
            };
            // A shell permission answer cannot authorize a protected path, and
            // a saved program does not either: check the whole words and the
            // paths written inside them before asks and saved programs.
            if let Err(response) =
                ctx.check_shell_escape_argument_targets(&req.id, &arguments.targets)
            {
                return response;
            }
            // The folder of such an argument may be outside the project.
            let unplaced = check_arguments && arguments.unplaced_relative;
            let mut written = Vec::new();
            if check_arguments {
                #[cfg(unix)]
                {
                    needs_card = run_once_check::needs_card(
                        &params.command,
                        &request_env,
                        arguments.unplaced_relative,
                    );
                }
                written = match run_once_check::check_written(
                    ctx,
                    &req.id,
                    &params.command,
                    &request_env,
                    &[analysis_workdir, cwd.as_path()],
                    arguments,
                ) {
                    Ok(written) => written,
                    Err(response) => return response,
                };
            }
            if let Err(response) =
                ctx.filter_bash_outside_asks(&req.id, &mut asks, local_trusted_shell)
            {
                return response;
            }
            if no_responder {
                card_cover = match retain_escape_safety_asks(
                    ctx,
                    &req.id,
                    host_grant_id.map(String::as_str),
                    &mut asks,
                    &scanned.borrow(),
                    &written,
                ) {
                    Ok(cover) => cover,
                    Err(response) => return response,
                };
            }
            card_cover.unread |= unplaced;
            if (no_responder && !asks.is_empty())
                || !permissions_granted_cover(&asks, &params.permissions_granted)
            {
                return crate::bash_permissions::permission_required(
                    &req.id,
                    &params.command,
                    asks,
                );
            }
        }
        #[cfg(unix)]
        let child_storage =
            crate::bash_background::storage_dir(ctx.config().storage_dir.as_deref());
        #[cfg(unix)]
        if let Some(grant_id) = host_grant_id {
            let environment = if let Some(snapshot) = crate::sandbox_spawn::frozen_provider_approval(
                ctx,
                grant_id,
                &principal,
                &params.env,
            ) {
                host_provider_failure = snapshot.failure;
                snapshot.environment
            } else {
                let mut overrides = params.env.clone();
                if req.worker_session() {
                    if let Err(error) = crate::agent_child_env::inject_worker_host_shims(
                        &child_storage,
                        &mut overrides,
                    ) {
                        return crate::bash_background::start_error::reply(
                            &req.id,
                            "child_environment_unavailable",
                            error,
                        );
                    }
                }
                crate::agent_child_env::managed_chat::apply_local(&mut overrides);
                crate::sandbox_spawn::approved_payload_environment(
                    &overrides,
                    &std::env::temp_dir(),
                )
            };
            host_escalation = Some(crate::sandbox_spawn::HostEscalationAttempt {
                grant_id: grant_id.clone(),
                command: execution_command.as_bytes().to_vec(),
                root,
                cwd: cwd.clone(),
                shell_path,
                environment,
            });
            spawn_workdir = cwd;
        } else {
            let prepared = match host_lane::prepare_environment(
                ctx,
                &cwd,
                &child_storage,
                &params.env,
                req.worker_session(),
                host_preflight,
            ) {
                Ok(prepared) => prepared,
                Err(error) => {
                    return crate::bash_background::start_error::reply(
                        &req.id,
                        "child_environment_unavailable",
                        error,
                    )
                }
            };
            let task_storage = crate::bash_background::task_storage_dir(ctx);
            let escape = host_lane::Escape {
                ctx,
                principal: &principal,
                root: &root,
                storage: &child_storage,
                task_storage: &task_storage,
                shell: params.shell,
                shell_spelling,
                shell_path: &shell_path,
                cwd: &cwd,
                command: &execution_command,
                session: req.session(),
            };
            // Allowing a program for the project never approved other folders,
            // so a command that names one always gets the card. So does one
            // with a part that only the person can judge.
            let matched = if card_cover.outside.is_empty() && !card_cover.unread && !needs_card {
                escape.mint_match(&prepared, &req.id, &params)
            } else {
                Ok(None)
            };
            match matched {
                Ok(Some(grant_id)) => {
                    let snapshot = prepared.snapshot;
                    host_provider_failure = snapshot.failure.clone();
                    host_escalation = Some(crate::sandbox_spawn::HostEscalationAttempt {
                        grant_id: grant_id.clone(),
                        command: execution_command.as_bytes().to_vec(),
                        root,
                        cwd: cwd.clone(),
                        shell_path,
                        environment: snapshot.environment.clone(),
                    });
                    crate::sandbox_spawn::save_provider_approval(ctx, &grant_id, snapshot);
                    spawn_workdir = cwd;
                    list_scanner_checked = true;
                }
                Ok(None) => {
                    card_cover.partly_read =
                        escape_card_partly_read(analysis_command, analysis_workdir, &root, &params);
                    return escape.file_card(&req.id, &params, prepared, card_cover);
                }
                Err(response) => return response,
            }
        }
        #[cfg(windows)]
        if let Some(grant_id) = host_grant_id {
            host_escalation = Some(crate::sandbox_spawn::HostEscalationAttempt {
                grant_id: grant_id.clone(),
                command: execution_command.as_bytes().to_vec(),
                root,
                cwd: cwd.clone(),
                shell_path,
                environment,
            });
            spawn_workdir = cwd;
        } else {
            let Some(shell) = pinned_shell else {
                return sandbox_escape_unavailable(&req.id);
            };
            let grant_id = match crate::sandbox_spawn::windows_host::mint(
                ctx,
                &principal,
                &crate::sandbox_spawn::HostEscalationAttempt {
                    grant_id: String::new(),
                    command: execution_command.as_bytes().to_vec(),
                    root: root.clone(),
                    cwd: cwd.clone(),
                    shell_path: shell_path.clone(),
                    environment,
                },
                shell,
            ) {
                Ok(grant_id) => grant_id,
                Err(error) => return Response::error(&req.id, "sandbox_escalation_denied", error),
            };
            use aft_engine::sandbox_spawn::sandbox_escape;
            if sandbox_escape::retain_host_escalation_for_escape(ctx, &grant_id).is_err() {
                return sandbox_escape_unavailable(&req.id);
            }
            let plan = sandbox_escape::EscapePlan {
                grant_id,
                command: params.command.clone(),
                cwd,
                shell: shell_path,
                escapes_level: crate::sandbox_spawn::effective_sandbox_mode(ctx, &principal),
                background: params.background || params.pty,
                reason: params
                    .escape_sandbox
                    .clone()
                    .expect("Windows escape reason"),
                partly_read: false,
            };
            card_cover.partly_read =
                escape_card_partly_read(analysis_command, analysis_workdir, &root, &params);
            return escape_card_required(ctx, &req.id, plan, card_cover);
        }
    }
    if host_requested && host_escalation.is_none() {
        return sandbox_escape_unavailable(&req.id);
    }
    // Only first-party strict requests may defer approval until the resolved
    // spawn plan proves containment. Relaxed denies protect only selected paths
    // (and are unenforced on Linux), so relaxed must ask just like off.
    let defer_permission_asks = crate::sandbox_spawn::native_sandbox_enforced(ctx, &principal)
        && crate::sandbox_spawn::effective_sandbox_mode(ctx, &principal)
            == crate::config::SandboxMode::Strict
        && !crate::sandbox_spawn::principal_requires_strict(&principal)
        && host_escalation.is_none();
    let launch_names = if remote_requested || remote.is_some() || host_requested || has_secrets {
        None
    } else {
        crate::agent_child_env::bash_launch_environment_names(
            &ctx.config(),
            &shell_path,
            &params.env,
        )
    };
    let safe_locale = crate::agent_child_env::bash_launch_locale_is_safe(
        launch_names.as_ref().map(|_| &params.env),
    );
    let unreadable_part = std::cell::Cell::new(None);
    let scan = || {
        if let Some(asks) = &shares.instead_of_scan {
            return asks.clone();
        }
        let (asks, part) = crate::bash_permissions::scan_report::unreadable_part_of(|| {
            scanner_permission_asks(
                &params,
                ctx,
                analysis_command,
                analysis_workdir,
                req.session(),
                defer_permission_asks,
                launch_names.as_ref(),
                safe_locale,
                may_use_cdpath,
                scan_shell,
            )
        });
        unreadable_part.set(part);
        asks
    };
    let mut escape_targets = crate::bash_permissions::scan::EscapeTargets::default();
    let mut permission_asks = if list_scanner_checked {
        Vec::new()
    } else if host_escalation.is_some() && crate::bash_permissions::no_shell_permission_responder()
    {
        // Read the line the way the escape branch above read it.
        let (asks, targets) = crate::bash_permissions::scan::capture_escape_targets(scan);
        escape_targets = targets;
        asks
    } else {
        scan()
    };
    if let Err(response) =
        ctx.filter_bash_outside_asks(&req.id, &mut permission_asks, local_trusted_shell)
    {
        return response;
    }
    #[cfg(any(unix, windows))]
    if let Some(escalation) = host_escalation
        .as_ref()
        .filter(|_| crate::bash_permissions::no_shell_permission_responder())
    {
        // The escape branch above already refused this rerun's remaining
        // safety asks; the person's card approved the command itself.
        if let Err(response) = retain_escape_safety_asks(
            ctx,
            &req.id,
            Some(&escalation.grant_id),
            &mut permission_asks,
            &escape_targets,
            &[],
        ) {
            return response;
        }
    }
    let scanner_requires_approval = !permission_asks.is_empty()
        && !permissions_granted_cover(&permission_asks, &params.permissions_granted);
    if !defer_permission_asks && scanner_requires_approval {
        let part = unreadable_part
            .take()
            .filter(|_| permission_asks.iter().any(|ask| ask.unreadable));
        let mut response =
            crate::bash_permissions::permission_required(&req.id, &params.command, permission_asks);
        crate::bash_permissions::name_unreadable_part(
            &mut response,
            &params.command,
            part.as_deref(),
        );
        return response;
    }

    // Rewrite (cat→read, grep→grep tool, append→edit, …) resolves relative
    // paths via ctx.validate_path, i.e. against the PROJECT ROOT — it has no
    // notion of the bash cwd. So it's only faithful when the effective workdir
    // IS the project root. With an explicit different `workdir`, a rewritten
    // `echo hi >> notes.txt` would write project_root/notes.txt instead of
    // workdir/notes.txt — silent wrong-file mutation. Rewrite is a pure
    // optimization, so skip it and let native bash (which honors cwd) run the
    // command verbatim when the workdir differs from the project root.
    if sandbox_requirement.is_none()
        && !params.shell.is_powershell()
        && ctx.config().bash.changed_files == crate::config::BashChangedFiles::Off
        && host_escalation.is_none()
        && remote.is_none()
        && params.env.is_empty()
        && workdir_matches_project_root(analysis_workdir, ctx)
    {
        if let Some(response) = crate::bash_rewrite::try_rewrite_for_request(
            analysis_command,
            &req.id,
            req.session_id.as_deref(),
            &req.host_tool_names(),
            ctx,
            &principal,
        ) {
            // The typed rewrite request already carries the public request ID,
            // so the bridge can correlate the handler response without a
            // second response mutation or a native fallback.
            return response;
        }
    } else {
        let reason = if params.shell.is_powershell() {
            "PowerShell syntax bypasses POSIX rewrite rules"
        } else if remote.is_some() {
            "runon sends the whole line to the remote runner"
        } else if host_escalation.is_some() {
            "host escalation owns process execution"
        } else if !params.env.is_empty() {
            "environment overrides require shell process execution"
        } else {
            "bash workdir differs from the project root"
        };
        let branch = if params.shell.is_powershell()
            || host_escalation.is_some()
            || remote.is_some()
            || !params.env.is_empty()
        {
            "dispatch.native.no_rule"
        } else {
            "dispatch.native.non_root_workdir"
        };
        crate::bash_rewrite::dispatch::record_native(
            &req.id,
            crate::bash_rewrite::catalog::ControlRole::Native,
            branch,
            reason,
        );
    }

    let env = (!params.env.is_empty()).then_some(params.env.clone());
    // pty:true silently implies background:true so agents don't need to know
    // both flags. The PTY runtime requires a polling lifecycle regardless.
    let effective_background = params.background || params.pty;
    // Treat ptyRows/ptyCols == 0 as "use default" so empty-sentinel-style
    // agent calls don't trip bounds validation.
    let pty_rows = params
        .pty_rows
        .filter(|v| *v > 0)
        .unwrap_or(DEFAULT_PTY_ROWS);
    let pty_cols = params
        .pty_cols
        .filter(|v| *v > 0)
        .unwrap_or(DEFAULT_PTY_COLS);
    let scanner_report = defer_permission_asks
        .then_some(permission_asks)
        .unwrap_or_default();
    let duplicate = ctx.bash_background().find_running_duplicate(
        req.session(),
        &execution_command,
        &duplicate_project_root,
        &spawn_workdir,
    );
    #[cfg(unix)]
    let secret_launch = match secret_preflight {
        Some(preflight) => match crate::bash_background::secrets::authorize(
            &req.id,
            &secret_labels,
            preflight,
            &params.env,
        ) {
            Ok(launch) => Some(launch),
            Err(response) => return response,
        },
        None => None,
    };
    // An approved Run once card: check the paths again now, just before the
    // command starts, since a link may have changed while the card waited
    // for the person. A match refuses and runs nothing.
    #[cfg(any(unix, windows))]
    if host_grant_id.is_some() && !req.worker_session() {
        let project_root = ctx.config().project_root.clone();
        let powershell = params.shell.is_powershell().then_some((
            analysis_command,
            analysis_workdir,
            project_root.as_deref(),
        ));
        if let Err(response) = run_once_check::recheck_at_launch(
            ctx,
            &req.id,
            &params.command,
            &request_env,
            &[analysis_workdir, spawn_workdir.as_path()],
            powershell,
            || {
                scanner_permission_asks(
                    &params,
                    ctx,
                    analysis_command,
                    analysis_workdir,
                    req.session(),
                    true,
                    None,
                    crate::agent_child_env::bash_launch_locale_is_safe(None),
                    may_use_cdpath,
                    scan_shell,
                );
            },
        ) {
            return response;
        }
    }
    let _local_delivery =
        crate::bash_background::secrets::local_call_scope(local_secret_call.eligible().cloned());
    let _git_context = local_secret_call.eligible().and_then(|call| {
        let db = ctx.db()?;
        Some(crate::bash_background::secrets::git_context_scope(
            crate::local_secret::approval::Context {
                stamp: call.scopes.authorization.stamp().clone(),
                project_root: ctx
                    .config()
                    .project_root
                    .clone()
                    .unwrap_or_else(|| spawn_workdir.clone()),
                session: req.session().into(),
                task_id: None,
                approval_waits: None,
                argv: Vec::new(),
                workdir: String::new(),
                purpose: String::new(),
            },
            db,
        ))
    });
    if remote.is_none() {
        settings_watch::expect(ctx, &params, &params.command, &requested_workdir);
    }
    let mut response = crate::bash_background::spawn_with_secrets(
        &req.id,
        req.session(),
        req.worker_session(),
        &execution_command,
        params.shell,
        shell_path,
        Some(spawn_workdir),
        env,
        hard_kill_for(&params),
        ctx,
        effective_background,
        params.notify_on_completion,
        params.compressed,
        params.pty,
        pty_rows,
        pty_cols,
        scanner_report,
        scanner_requires_approval,
        host_escalation,
        remote,
        #[cfg(unix)]
        secret_launch,
    );
    if response.success {
        let object = response
            .data
            .as_object_mut()
            .expect("successful bash spawn response is an object");
        if let Some(duplicate) = duplicate {
            object.insert(
                "_bash_duplicate_warning".to_string(),
                json!(format_duplicate_warning(&duplicate)),
            );
        }
        if let Some(failure) = host_provider_failure {
            object.insert("_bash_env_provider_failure".into(), json!(failure));
        }
        let mut lines =
            settings_notices::for_command(ctx, req.session(), project_trusted, &filter_registry);
        if !disclosure.is_empty()
            && ctx
                .bash_background()
                .claim_bash_env_disclosure(req.session())
        {
            lines.extend(disclosure.lines);
        }
        if !lines.is_empty() {
            object.insert("_bash_env_keys".to_string(), json!({"lines": lines}));
        }
    }
    response
}

/// Check a sudo command and either start it with the person's approval or ask
/// for that approval. The caller waits for the person outside the command's
/// startup and dispatches the command again with the grant it got, so every
/// check here runs again right before the start.
#[cfg(unix)]
fn handle_sudo(
    req: &RawRequest,
    ctx: &AppContext,
    params: &BashParams,
    command: crate::local_secret::sudo_shape::SudoCommand,
    eligible: &crate::local_secret::eligibility::EligibleCall,
) -> Response {
    use crate::local_secret::refusal::{NothingGiven, Program, Refusal};
    use crate::local_secret::{statement, sudo, sudo_approval};
    let fail = |refusal: Refusal<'_>| {
        Response::error(&req.id, refusal.code(), refusal.render_for(Program::Sudo))
    };
    if let Err(error) = crate::local_secret::env_names::check_request(&params.env) {
        return fail(error);
    }
    if let Err(error) = sudo::validate_account(&command) {
        return fail(error);
    }
    let fields = params.sudo.as_ref().expect("managed sudo has fields");
    let workdir = resolve_workdir(params.workdir.as_deref(), ctx);
    let argv_text = match statement::quote_argv(&command.argv) {
        Ok(text) => text,
        Err(e) => return fail(e),
    };
    let plan = sudo_approval::SudoPlan {
        authorization: eligible.scopes.authorization.stamp().clone(),
        lifetime: eligible.scopes.lifetime.stamp().clone(),
        project_root: ctx
            .config()
            .project_root
            .clone()
            .unwrap_or_else(|| workdir.clone()),
        session: req.session().into(),
        argv: command.argv,
        account: command.account,
        workdir: workdir.to_string_lossy().into_owned(),
        folder: sudo_approval::Folder::of(&workdir),
        purpose: fields.purpose.clone(),
        expects: fields.expects.clone(),
        undoable: fields.undoable,
    };
    if let Err(e) = statement::Request::sudo_password(
        &plan.authorization,
        statement::Command {
            argv: &plan.argv,
            workdir: &plan.workdir,
        },
        statement::SudoTarget {
            user: plan.account.clone(),
        },
        statement::SudoDetails {
            purpose: &plan.purpose,
            expects: &plan.expects,
            undoable: plan.undoable,
        },
    ) {
        return fail(e);
    }
    if let Err(path) = sudo_approval::verify_binary(req.session()) {
        return fail(Refusal::SudoBinaryUntrusted {
            path: &path.to_string_lossy(),
        });
    }
    if ctx.db().is_none() {
        return fail(Refusal::SecretApprovalUnavailable);
    }
    if crate::local_secret::authorization::for_call(&plan.authorization, &plan.lifetime).is_none() {
        return fail(Refusal::nothing(Program::Sudo, NothingGiven::AskerEnded));
    }
    let Some(grant) = params
        .permissions_granted
        .iter()
        .find(|permission| sudo_approval::is_grant(permission))
    else {
        return plan.approval_required(&req.id);
    };
    let approved = match sudo_approval::take(grant, &plan) {
        Ok(approved) => approved,
        Err(e) => return fail(e),
    };
    ctx.bash_background().set_local_secret_scrubbing(true);
    let handoff = sudo::Handoff {
        argv: plan.argv,
        approved,
        registry: ctx.bash_background().clone(),
        session: plan.session,
        mask_scope: plan.authorization,
    };
    settings_watch::expect(ctx, params, &argv_text, &workdir);
    match sudo::with_handoff(handoff, || {
        crate::bash_background::spawn_with_secrets(
            &req.id,
            req.session(),
            req.worker_session(),
            &argv_text,
            crate::bash_background::BashShell::Bash,
            PathBuf::from(crate::local_secret::sudo_shape::SUDO_PATH),
            Some(workdir),
            None,
            hard_kill_for(params),
            ctx,
            false,
            params.notify_on_completion,
            params.compressed,
            false,
            DEFAULT_PTY_ROWS,
            DEFAULT_PTY_COLS,
            Vec::new(),
            false,
            None,
            None,
            None,
        )
    }) {
        Ok(response) => response,
        Err(e) => fail(e),
    }
}

fn sandbox_escape_unavailable(id: &str) -> Response {
    use aft_engine::sandbox_spawn::sandbox_escape::{UNAVAILABLE, UNAVAILABLE_CODE};
    Response::error(id, UNAVAILABLE_CODE, UNAVAILABLE)
}

fn format_duplicate_warning(
    task: &crate::bash_background::registry::DuplicateRunningTask,
) -> String {
    let age = format_duplicate_task_age(task.age);
    let session = if task.same_session {
        "same session"
    } else {
        "another session"
    };
    format!(
        "Warning: identical command already running as task {} (age {age}; {session}).",
        task.task_id
    )
}

fn format_duplicate_task_age(age: Duration) -> String {
    let seconds = age.as_secs();
    match seconds {
        0..=59 => format!("{seconds}s ago"),
        60..=3599 => format!("{}m{:02}s ago", seconds / 60, seconds % 60),
        _ => format!("{}h{:02}m ago", seconds / 3600, (seconds % 3600) / 60),
    }
}

fn validate_pty_dimensions(rows: Option<u16>, cols: Option<u16>) -> Result<(), &'static str> {
    // 0 is silently treated as "use default" (see handle()); only reject
    // explicit out-of-bound positive values.
    if rows.is_some_and(|value| value > MAX_PTY_ROWS) {
        return Err("ptyRows must be an integer between 1 and 60");
    }
    if cols.is_some_and(|value| value > MAX_PTY_COLS) {
        return Err("ptyCols must be an integer between 1 and 140");
    }
    Ok(())
}

/// Service approval or prior trust authorizes the project tier. For the trust
/// list, a linked worktree inherits its main checkout's trust.
fn project_env_trusted(ctx: &AppContext) -> bool {
    let config = ctx.config();
    if ctx.project_bash_settings_approved(&config) {
        return true;
    }
    let Some(root) = config.project_root.as_ref() else {
        return false;
    };
    let staged = crate::bash_background::task_storage_dir(ctx);
    let storage = ctx.storage_dir();
    crate::compress::trust::is_project_env_trusted_for(
        &storage,
        root,
        Some(&staged),
        &ctx.project_env_permission(),
    )
}

fn blocked_env_var(env: &HashMap<String, String>) -> Option<&str> {
    crate::bash_env::first_blocked_env_key(env)
}

fn blocked_env_var_refusal(id: &str, name: &str) -> Response {
    Response::error(
        id,
        "blocked_env_var",
        format!("bash env contains blocked variable: {name}"),
    )
}

fn permissions_granted_cover(
    asks: &[crate::bash_permissions::PermissionAsk],
    granted: &[String],
) -> bool {
    if asks.is_empty() {
        return true;
    }
    if granted.is_empty() {
        return false;
    }

    asks.iter().all(|ask| match ask.kind {
        crate::bash_permissions::PermissionKind::ExternalDirectory => {
            !ask.targets.is_empty()
                && ask.targets.iter().all(|target| {
                    granted
                        .iter()
                        .any(|grant| external_approval_covers(grant, target))
                })
        }
        crate::bash_permissions::PermissionKind::Bash => ask
            .patterns
            .iter()
            .chain(ask.always.iter())
            .any(|pattern| granted.iter().any(|grant| grant == pattern)),
    })
}

fn external_approval_covers(granted: &str, target: &crate::access_policy::AccessGrant) -> bool {
    use crate::access_policy::{AccessGrant, AccessOperation, GrantKind};
    // Compare Windows identities without rewriting host patterns or stored targets.
    let path = Path::new(granted);
    #[cfg(windows)]
    let normalized_grant = crate::windows_path::normalize_windows_path(path);
    #[cfg(windows)]
    let path = normalized_grant.as_path();
    let target_path = target.path.as_path();
    #[cfg(windows)]
    let normalized_target = crate::windows_path::normalize_windows_path(target_path);
    #[cfg(windows)]
    let target_path = normalized_target.as_path();
    let (path, kind) = if path.file_name().is_some_and(|name| name == "*") {
        let Some(parent) = path.parent() else {
            return false;
        };
        (parent, GrantKind::Subtree)
    } else {
        (path, GrantKind::File)
    };
    path.is_absolute()
        && AccessGrant {
            path: path.to_path_buf(),
            kind,
            operation: AccessOperation::Read,
        }
        .covers_kind(AccessOperation::Read, target_path, target.kind)
}

/// The shell scanner's asks for one command. The scanner runs when the
/// caller requested it, when bash permissions are configured, or when
/// `force_scan` is set.
///
/// The explicit PowerShell tool keeps its exact-command approval path. The
/// default shell tool scans using the grammar of the shell that will run it.
fn scanner_permission_asks(
    params: &BashParams,
    ctx: &AppContext,
    analysis_command: &str,
    analysis_workdir: &Path,
    session: &str,
    force_scan: bool,
    launch_names: Option<&std::collections::HashSet<String>>,
    safe_locale: bool,
    may_use_cdpath: bool,
    scan_shell: ScanShell,
) -> Vec<crate::bash_permissions::PermissionAsk> {
    if params.shell.is_powershell() {
        conservative_powershell_permission_asks(&params.command)
    } else if force_scan || params.permissions_requested || ctx.config().bash_permissions {
        settings_watch::listen(&params.command, analysis_workdir, || {
            crate::bash_permissions::scan::scan_with_cwd_for_session_and_launch_env(
                analysis_command,
                ctx,
                analysis_workdir,
                session,
                launch_names,
                safe_locale,
                may_use_cdpath,
                scan_shell,
            )
        })
    } else {
        Vec::new()
    }
}

/// The asks that survive an escape on a route with nobody to answer shell
/// questions. The server scans every escape requested by a top-level agent to
/// apply host allow/ask/deny rules. The scanner emits a plain Bash pattern ask
/// for any command, but the person's escape card approves the exact command,
/// so drop those plain patterns unless `bash_permissions` is configured.
///
/// Questions about folders outside the project and about a command that AFT
/// can't read are dropped too when the card can stand for them (see
/// `take_outside_asks_for_escape_card`), and what the card then covers is
/// returned. `grant_id` names the
/// approval of a rerun: its card stands only for the targets found when it
/// was filed, so a new one keeps its question. Only a new plain name that a
/// wildcard matches in the same folder is no surprise. `other` holds what the
/// scan found beside its asks, `written` the paths found in the text.
#[cfg(any(unix, windows))]
fn retain_escape_safety_asks(
    ctx: &AppContext,
    req_id: &str,
    grant_id: Option<&str>,
    asks: &mut Vec<crate::bash_permissions::PermissionAsk>,
    other: &crate::bash_permissions::scan::EscapeTargets,
    written: &[crate::access_policy::AccessGrant],
) -> Result<EscapeCardCover, Response> {
    use crate::access_policy::{AccessGrant, AccessOperation, GrantKind};
    use aft_engine::sandbox_spawn::sandbox_escape::outside_targets_covered;

    let mut remaining = asks.clone();
    let mut cover =
        ctx.take_outside_asks_for_escape_card(req_id, &mut remaining, other, written)?;
    let outside = &mut cover.outside;
    // The folders of matched names, each as itself and not with its contents.
    let matched: std::collections::HashSet<_> = other.matched.iter().collect();
    let mut folders: Vec<AccessGrant> = Vec::new();
    outside.retain(|target| {
        let folder = target
            .path
            .parent()
            .filter(|_| matched.contains(&target.path));
        if let Some(folder) = folder {
            if !folders.iter().any(|known| known.path == folder) {
                folders.push(AccessGrant {
                    path: folder.to_owned(),
                    operation: AccessOperation::Read,
                    kind: GrantKind::File,
                });
            }
        }
        folder.is_none() || grant_id.is_none()
    });
    outside.append(&mut folders);
    if grant_id.is_none_or(|id| outside_targets_covered(ctx, id, &cover.outside, cover.unread)) {
        *asks = remaining;
    } else {
        cover = EscapeCardCover::default();
    }
    if ctx.config().bash_permissions {
        return Ok(cover);
    }
    asks.retain(|ask| {
        ask.kind != crate::bash_permissions::PermissionKind::Bash
            || ask.reason.is_some()
            || ask.unreadable
            || ask.always.is_empty()
            || !ask.targets.is_empty()
    });
    Ok(cover)
}

/// Whether AFT's scanner couldn't read every part of the command about to be
/// carded. Computed at filing only, so it never runs on commands that saved
/// programs already cover or that another question stops first.
#[cfg(any(unix, windows))]
fn escape_card_partly_read(
    command: &str,
    workdir: &Path,
    root: &Path,
    params: &BashParams,
) -> bool {
    let shell = if params.shell.is_powershell() {
        Some(crate::bash_permissions::scan_report::Shell::PowerShell)
    } else {
        None
    };
    crate::bash_permissions::scan_report::partly_read_of(
        command,
        root,
        workdir,
        shell,
        std::time::Duration::from_secs(2),
    )
}

/// The reply that asks for the escape card. `cover` tells what the card stands
/// for beside the command.
#[cfg(any(unix, windows))]
fn escape_card_required(
    ctx: &AppContext,
    req_id: &str,
    plan: aft_engine::sandbox_spawn::sandbox_escape::EscapePlan,
    cover: EscapeCardCover,
) -> Response {
    use aft_engine::sandbox_spawn::sandbox_escape;

    let covers_outside = cover.unread || !cover.outside.is_empty();
    if covers_outside {
        sandbox_escape::cover_outside_targets(ctx, &plan.grant_id, cover.outside, cover.unread);
    }
    let mut plan = plan;
    plan.partly_read = cover.partly_read;
    let mut response = Response::error_with_data(
        req_id,
        sandbox_escape::REQUIRED_CODE,
        sandbox_escape::APPROVAL_REQUIRED,
        json!({"sandbox_escape": plan}),
    );
    if covers_outside {
        response.data[sandbox_escape::CARD_COVERS_OUTSIDE] = json!(true);
    }
    response
}

fn conservative_powershell_permission_asks(
    command: &str,
) -> Vec<crate::bash_permissions::PermissionAsk> {
    vec![crate::bash_permissions::PermissionAsk {
        kind: crate::bash_permissions::PermissionKind::Bash,
        patterns: vec![command.to_string()],
        always: Vec::new(),
        reason: None,
        unreadable: false,
        directories: None,
        copy_budget_only: false,
        targets: Vec::new(),
    }]
}

fn default_compressed() -> bool {
    true
}

fn default_notify_on_completion() -> bool {
    true
}

/// Is the effective bash workdir the same directory as the project root? Used
/// to gate command rewriting, which resolves relative paths against the project
/// root and would otherwise target the wrong file when an explicit workdir
/// differs. Canonicalizes both sides so a relative workdir or a /var↔/private/var
/// symlink alias still compares equal; falls back to a plain compare when
/// canonicalization fails (e.g. a not-yet-existing dir — native bash handles it).
fn workdir_matches_project_root(workdir: &Path, ctx: &AppContext) -> bool {
    let Some(root) = ctx.config().project_root.clone() else {
        // No project root → rewrite handlers resolve against process cwd via
        // default_workdir, which equals the workdir default here. Only match when
        // the caller didn't pass a divergent explicit workdir.
        return workdir == default_workdir(ctx);
    };
    let canon = |p: &Path| std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
    canon(workdir) == canon(&root) || workdir == root
}

fn default_workdir(ctx: &AppContext) -> PathBuf {
    // Prefer the configured project root so bash commands run against the
    // user's project rather than the (often unrelated) cwd of the long-lived
    // aft worker process. Falls back to process cwd only when no project root
    // is configured (e.g. direct CLI usage).
    if let Some(root) = ctx.config().project_root.clone() {
        return root;
    }
    std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."))
}

/// Check `return_paths` and hand them to the remote launch, before anything
/// runs. They need `runon`: only a remote run has files to copy back. Each
/// path must name a file inside the copied checkout and pass the session's
/// path policy, including checks for symlinks that lead outside the checkout.
fn attach_return_paths(
    req_id: &str,
    ctx: &AppContext,
    params: &BashParams,
    workdir: &Path,
    remote: &mut Option<crate::bash_background::RemoteLaunch>,
) -> Result<(), Response> {
    use crate::bash_background::registry::return_files::{
        check_requested_paths, resolve_destination, NotReturned,
    };
    if params.return_paths.is_empty() {
        return Ok(());
    }
    let refused = |message: String| Response::error(req_id, "return_paths_refused", message);
    let Some(launch) = remote.as_mut().filter(|_| params.runon.is_some()) else {
        return Err(refused(
            "return_paths refused: return_paths needs runon; a local command already writes its files here"
                .into(),
        ));
    };
    // The runner copies the checkout containing workdir, which may be a linked
    // worktree outside the session's project. Containment still applies even
    // when the session permits other tools to write outside its project.
    let (resolved_workdir, checkout) =
        crate::bash_background::registry::remote::return_paths_workdir(workdir);
    let config = ctx.config();
    let root = checkout
        .as_deref()
        .or(config.project_root.as_deref())
        .unwrap_or(workdir);
    let root = std::fs::canonicalize(root).map_err(|error| {
        refused(format!(
            "return_paths refused: cannot resolve the project root {}: {error}",
            root.display()
        ))
    })?;
    let checked = check_requested_paths(&params.return_paths, &resolved_workdir, &root).map_err(
        |message| {
            refused(format!(
                "return_paths refused: {message}; the command did not run"
            ))
        },
    )?;
    for path in &checked {
        let shown = path.escape_default();
        if let Err(response) = ctx.validate_path(req_id, &workdir.join(path)) {
            // A question must reach the person as it is.
            if crate::access_policy::is_access_request(&response) {
                return Err(response);
            }
            let reason = response.data["message"]
                .as_str()
                .unwrap_or("the path is not allowed")
                .to_string();
            return Err(refused(format!(
                "return_paths refused: {shown}: {reason}; the command did not run"
            )));
        }
        match resolve_destination(&root, &workdir.join(path)) {
            Ok(_) => {}
            Err(NotReturned::LocalWrite { error }) => {
                return Err(refused(format!(
                    "return_paths refused: {shown}: {error}; the command did not run"
                )))
            }
            Err(_) => {
                return Err(refused(format!(
                    "return_paths refused: {shown} resolves outside the project; the command did not run"
                )))
            }
        }
    }
    launch.return_paths = checked;
    Ok(())
}

fn resolve_workdir(workdir: Option<&Path>, ctx: &AppContext) -> PathBuf {
    let root = default_workdir(ctx);
    match workdir {
        Some(path) if path.is_absolute() => path.to_path_buf(),
        // Resolve once so permissions, rewriting, escalation, and the child
        // all use the project-relative directory, not the daemon's cwd.
        Some(path) => root.join(path),
        None => root,
    }
}

fn infer_cd_workdir<'a>(
    line: &'a str,
    cwd: &Path,
    may_use_cdpath: bool,
) -> Option<(&'a str, PathBuf)> {
    let (prefix, rest) = line.trim_start_matches([' ', '\t']).split_once("&&")?;
    let dir = prefix.strip_prefix("cd ")?.trim_matches([' ', '\t']);
    let rest = rest.trim_start_matches([' ', '\t', '\n']);
    // Apart from the HOME forms below, the directory must be a literal word.
    if dir.is_empty()
        || dir.starts_with('-')
        || dir.chars().any(char::is_whitespace)
        || dir.contains([
            '\'', '"', '$', '\\', '`', '*', '?', '[', '{', '|', '&', ';', '<', '>', '(', ')', '#',
        ])
        || rest.is_empty()
        || rest.starts_with(['#', ';', '&', '|'])
    {
        return None;
    }
    let expanded_home;
    let dir = if let Some(suffix) = dir.strip_prefix('~') {
        if !suffix.is_empty() && !suffix.starts_with('/') {
            return None;
        }
        // Bash's env argument, bash.env config, and shell environment providers
        // cannot set HOME. Local children inherit it from this process. Append
        // the suffix as text: Path::join would replace HOME with a rooted suffix.
        let mut home = std::env::var_os("HOME").filter(|home| !home.is_empty())?;
        if home.as_encoded_bytes().starts_with(b"-") {
            return None;
        }
        home.push(suffix);
        expanded_home = PathBuf::from(home);
        expanded_home.as_path()
    } else {
        Path::new(dir)
    };
    // Bash can search CDPATH instead of using cwd for an ordinary relative word.
    if may_use_cdpath && !dir.is_absolute() && !dir.starts_with(".") && !dir.starts_with("..") {
        return None;
    }
    let workdir = cwd.join(dir);
    // Looking through the directory also checks search permission; statting
    // just its entry can succeed even when the shell could not enter it.
    workdir.join(".").is_dir().then_some((rest, workdir))
}

/// Inject spawn outcomes into the same piped retry policy used on Windows.
/// This adapter preserves the existing test diagnostics; it has no retry loop.
#[cfg(test)]
fn try_spawn_with_fallback<C, F>(
    candidates: &[aft_engine::test_bridge::bash_remote::WindowsShell],
    mut try_one: F,
) -> Result<C, String>
where
    F: FnMut(&aft_engine::test_bridge::bash_remote::WindowsShell) -> std::io::Result<C>,
{
    use aft_engine::test_bridge::bash_remote::{
        spawn_piped_candidates, CandidateFailure, PipedAttemptError,
    };
    match spawn_piped_candidates(candidates, |shell, _| {
        try_one(shell).map_err(PipedAttemptError::Spawn)
    }) {
        Ok((child, _, _)) => Ok(child),
        Err(CandidateFailure::Stopped {
            index,
            error: PipedAttemptError::Spawn(error),
        }) => Err(format!(
            "failed to spawn bash command via {}: {error}",
            aft_engine::test_bridge::bash_remote::windows_shell_binary(&candidates[index])
        )),
        Err(CandidateFailure::Exhausted { last }) => {
            let last_error = match last {
                Some((index, PipedAttemptError::Spawn(error))) => {
                    format!(
                        "{}: {error}",
                        aft_engine::test_bridge::bash_remote::windows_shell_binary(
                            &candidates[index]
                        )
                    )
                }
                _ => "no candidates were attempted".into(),
            };
            Err(format!("failed to spawn bash command: no Windows shell could be spawned. Last error: {last_error}. PATH-probed candidates: {:?}",
                candidates.iter().map(aft_engine::test_bridge::bash_remote::windows_shell_binary).collect::<Vec<_>>()))
        }
        Err(CandidateFailure::Stopped {
            error: PipedAttemptError::Setup(message),
            ..
        }) => Err(message),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(not(windows))]
    use aft_engine::test_bridge::bash_remote::BgTaskRegistryTestExt as _;
    use aft_engine::test_bridge::bash_remote::SpawnPlanTestExt as _;
    #[cfg(windows)]
    use aft_engine::test_bridge::bash_remote::WindowsShell;

    #[test]
    fn standalone_runon_is_refused_by_name_even_with_remote_execution_enabled() {
        for enabled in [false, true] {
            let root = tempfile::tempdir().unwrap();
            let storage = tempfile::tempdir().unwrap();
            let mut config = crate::config::Config::default();
            config.project_root = Some(root.path().into());
            config.storage_dir = Some(storage.path().into());
            config.remote_exec.enabled = enabled;
            config.remote_exec.enabled = true;
            config.sandbox.profile.head = crate::config::SandboxMode::Off;
            let ctx =
                crate::test_context(Box::new(crate::parser::TreeSitterProvider::new()), config);
            let marker = root.path().join("must-not-run-locally");
            let req = RawRequest {
                id: "standalone-runon".into(),
                command: "bash".into(),
                lsp_hints: None,
                session_id: Some("standalone".into()),
                params: serde_json::json!({
                    "command": format!("echo SHOULD_NOT_RUN > \"{}\"", marker.display()),
                    "runon": "linux"
                }),
            };
            let response = handle(&req, &ctx);
            assert!(!response.success, "{response:?}");
            assert_eq!(response.data["code"], "remote_run_refused");
            assert!(
                response.data["message"].as_str().unwrap().contains("runon"),
                "{response:?}"
            );
            assert!(!marker.exists(), "unsupported runon must never run locally");
        }
    }

    fn ctx_with_root(root: &std::path::Path) -> AppContext {
        crate::test_context(
            Box::new(crate::parser::TreeSitterProvider::new()),
            crate::config::Config {
                project_root: Some(root.to_path_buf()),
                ..crate::config::Config::default()
            },
        )
    }

    #[cfg(unix)]
    #[test]
    fn a_reply_that_asks_names_the_part_it_cannot_read() {
        use aft_engine::test_bridge::bash_remote::with_spawn_plan_for_test;

        let project = tempfile::tempdir().unwrap();
        let storage = tempfile::tempdir().unwrap();
        let ctx = spawn_test_context(project.path(), storage.path());
        ctx.update_config(|config| config.sandbox.profile.head = crate::config::SandboxMode::Off);
        for (command, unreadable, part) in [
            ("git status; eval \"$CMD\"", true, json!("eval \"$CMD\"")),
            ("git status; eval\t\"$CMD\"", true, json!("eval \"$CMD\"")),
            // Naming the whole command as its own unreadable part helps nobody.
            ("eval \"$CMD\"", true, json!(null)),
            ("git status", false, json!(null)),
        ] {
            let mut request = spawn_test_request("unreadable-part", command, false);
            request.params["params"]["permissions_requested"] = json!(true);
            let response = with_spawn_plan_for_test(
                crate::sandbox_spawn::SpawnPlan::refused_for_test("unexpected_spawn"),
                || handle(&request, &ctx),
            );
            let asks = response.data["asks"].as_array().unwrap();
            assert_eq!(
                asks.iter().any(|ask| ask["unreadable"] == true),
                unreadable,
                "{response:?}"
            );
            assert_eq!(response.data["unreadable_part"], part, "{command:?}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn launch_env_request_override_is_not_a_private_shell_variable() {
        use crate::sandbox_spawn::SpawnPlan;
        use aft_engine::test_bridge::bash_remote::with_spawn_plan_for_test;

        // Shell startup settings can make the launch environment unknowable.
        // Keep the empty-override control independent of the test runner's shell.
        const CHILD: &str = "AFT_BASH_LAUNCH_ENV_TEST_CHILD";
        if std::env::var_os(CHILD).is_none() {
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "commands::bash::tests::launch_env_request_override_is_not_a_private_shell_variable",
                    "--nocapture",
                ])
                .env_clear()
                .env("PATH", "/usr/bin:/bin")
                .env(CHILD, "1")
                .output()
                .unwrap();
            let stdout = String::from_utf8_lossy(&output.stdout);
            assert!(
                output.status.success() && stdout.contains("1 passed"),
                "{stdout}\n{}",
                String::from_utf8_lossy(&output.stderr)
            );
            return;
        }

        let project = tempfile::tempdir().unwrap();
        let storage = tempfile::tempdir().unwrap();
        let ctx = spawn_test_context(project.path(), storage.path());
        ctx.update_config(|config| config.sandbox.profile.head = crate::config::SandboxMode::Off);
        // A bare expansion could be a Git option independently of the write.
        let command = "SCANNER_FIXTURE_SHA=abc; git show \"refs/heads/$SCANNER_FIXTURE_SHA\"";
        for (env, unreadable) in [
            (json!({}), false),
            (json!({ "SCANNER_FIXTURE_SHA": "ambient" }), true),
        ] {
            let mut request = spawn_test_request("launch-environment", command, false);
            request.params["params"]["permissions_requested"] = json!(true);
            request.params["params"]["env"] = env;
            let response =
                with_spawn_plan_for_test(SpawnPlan::refused_for_test("unexpected_spawn"), || {
                    handle(&request, &ctx)
                });
            assert_eq!(
                response.data["code"], ERROR_PERMISSION_REQUIRED,
                "{response:?}"
            );
            let asks = response.data["asks"].as_array().unwrap();
            assert_eq!(
                asks.iter().any(|ask| ask["unreadable"] == true),
                unreadable,
                "{response:?}"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn external_file_approval_survives_scope_probe_timeout() {
        let project = tempfile::tempdir().unwrap();
        // System temporary paths are exempt from external-directory asks, so
        // use a distinct non-temporary parent to exercise the real scanner.
        let scratch = std::env::current_dir()
            .unwrap()
            .join("target/approval-scope-tests");
        std::fs::create_dir_all(&scratch).unwrap();
        let outside = tempfile::tempdir_in(&scratch).unwrap();
        let parent = crate::policy_path::policy_path(outside.path());
        let file = parent.join("file.txt");
        let command = format!("cat \"{}\"", file.display());
        let stall = crate::bounded_io::stall_helper(&parent);
        let first = crate::bash_permissions::scan::scan_with_project_root(
            &command,
            project.path(),
            project.path(),
        );
        stall
            .reached
            .recv_timeout(std::time::Duration::from_secs(30))
            .unwrap();
        let external = first
            .iter()
            .find(|ask| {
                matches!(
                    ask.kind,
                    crate::bash_permissions::PermissionKind::ExternalDirectory
                )
            })
            .unwrap();
        assert_eq!(external.patterns, [file.to_string_lossy()]);
        let granted: Vec<String> = first
            .iter()
            .flat_map(|ask| {
                if ask.always.is_empty() {
                    ask.patterns.clone()
                } else {
                    ask.always.clone()
                }
            })
            .collect();
        drop(stall);
        let retry = crate::bash_permissions::scan::scan_with_project_root(
            &command,
            project.path(),
            project.path(),
        );
        let external = retry
            .iter()
            .find(|ask| {
                matches!(
                    ask.kind,
                    crate::bash_permissions::PermissionKind::ExternalDirectory
                )
            })
            .unwrap();
        assert_eq!(external.patterns, [format!("{}/*", parent.display())]);
        assert!(
            permissions_granted_cover(&retry, &granted),
            "the approved file must not ask again after its folder becomes eligible"
        );

        let sibling = parent.join("sibling.txt");
        let batch = crate::bash_permissions::scan::scan_with_project_root(
            &format!("cat \"{}\" \"{}\"", file.display(), sibling.display()),
            project.path(),
            project.path(),
        );
        let external: Vec<_> = batch
            .iter()
            .filter(|ask| {
                matches!(
                    ask.kind,
                    crate::bash_permissions::PermissionKind::ExternalDirectory
                )
            })
            .collect();
        assert_eq!(
            external.len(),
            1,
            "the displayed folder asks are deduplicated"
        );
        assert_eq!(external[0].targets.len(), 2);
        assert!(
            !permissions_granted_cover(&batch, &granted),
            "one approved file cannot cover a deduplicated sibling"
        );
        let mut both = granted;
        both.push(sibling.to_string_lossy().into_owned());
        assert!(permissions_granted_cover(&batch, &both));
    }

    #[test]
    fn bash_permissions_roundtrip_unknown_cwd_requires_exact_command() {
        use crate::bash_permissions::{scan::scan_with_project_root, PermissionKind};
        let project = tempfile::tempdir().unwrap();
        // Before `--`, the destination expansion could supply an rsync option.
        for command in [
            "mkdir -p \"$DEST\" && rsync -a source/ \"$DEST/\" && cd \"$DEST\" && shasum -c checksums",
            "mkdir -p \"$DEST\" && rsync -a source/ \"$DEST/\" && cd \"$DEST\" && cat checksums",
        ] {
            assert_unreadable_bash_scan(command, project.path());
        }
        for command in [
            "cd \"$DEST\" && rm -rf build",
            "mkdir -p \"$DEST\" && rsync -a -- source/ \"$DEST/\" && cd \"$DEST\" && shasum -c checksums",
            "mkdir -p \"$DEST\" && rsync -a -- source/ \"$DEST/\" && cd \"$DEST\" && cat checksums",
            "cd \"$DEST\" && cat < checksums",
            "pushd \"$DEST\" && cp -R source/ copy/",
        ] {
            let first = scan_with_project_root(command, project.path(), project.path());
            let grants: Vec<_> = first.iter().flat_map(|ask| {
                if ask.always.is_empty() { &ask.patterns } else { &ask.always }
            }).cloned().collect();
            let retry = scan_with_project_root(command, project.path(), project.path());
            assert!(permissions_granted_cover(&retry, &grants),
                "command={command}, grants={grants:?}, asks={retry:?}");
            let exact = retry.iter().find(|ask| ask.reason.as_deref() == Some(crate::bash_permissions::scan::UNKNOWN_CWD_PERMISSION_REASON))
                .unwrap_or_else(|| panic!("the unknown cwd requires exact-command approval: {command}; asks={retry:?}"));
            assert_eq!(exact.kind, PermissionKind::Bash);
            assert_eq!(exact.patterns, [command]);
            assert!(exact.always.is_empty(), "unknown cwd must not offer a folder or reusable command grant");
            assert!(!permissions_granted_cover(&retry, &[command.into()]),
                "exact-command approval cannot replace individual command approvals");
            assert!(!permissions_granted_cover(&retry, &["build".into(), "rm *".into(), "*".into()]),
                "relative paths and reusable commands cannot approve an unknown cwd");
        }
    }

    #[test]
    fn bash_permissions_roundtrip_external_copy_shapes() {
        use crate::bash_permissions::scan::scan_with_project_root;

        let scratch = std::env::current_dir()
            .unwrap()
            .join("target/bash-roundtrip");
        std::fs::create_dir_all(&scratch).unwrap();
        let fixture = tempfile::tempdir_in(scratch).unwrap();
        let project = fixture.path().join("project");
        let source = fixture.path().join("source");
        let worker = fixture.path().join("worker/.cortexkit/internal-docs/copy");
        std::fs::create_dir_all(&project).unwrap();
        std::fs::create_dir_all(&source).unwrap();
        #[cfg(unix)]
        let destinations = {
            let alias = fixture.path().join("home-alias");
            std::os::unix::fs::symlink(fixture.path(), &alias).unwrap();
            vec![worker, alias.join("worker/.cortexkit/internal-docs/copy")]
        };
        #[cfg(not(unix))]
        let destinations = vec![worker];
        for exists in [false, true] {
            if exists {
                std::fs::create_dir_all(&destinations[0]).unwrap();
            }
            for destination in &destinations {
                let src = source.display();
                let dst = destination.display();
                let commands = [
                    format!("mkdir -p '{dst}'"),
                    format!("rsync -a '{src}' '{dst}'"),
                    format!("rsync -a '{src}/' '{dst}'"),
                    format!("rsync -a '{src}' '{dst}/'"),
                    format!("rsync -a '{src}/' '{dst}/'"),
                    format!("cp -R '{src}/' '{dst}/'"),
                    format!("cd '{dst}' && cat checksums"),
                    format!("mkdir -p '{dst}' && rsync -a '{src}/' '{dst}/' && cd '{dst}' && shasum -c checksums"),
                    format!("mkdir -p '{dst}' && cp -R '{src}/' '{dst}/' && cd '{dst}' && cat checksums"),
                ];
                for command in commands {
                    let first = scan_with_project_root(&command, &project, &project);
                    assert!(!first.is_empty(), "{command}");
                    for always in [false, true] {
                        let grants: Vec<_> = first
                            .iter()
                            .flat_map(|ask| {
                                if always && !ask.always.is_empty() {
                                    &ask.always
                                } else {
                                    &ask.patterns
                                }
                            })
                            .cloned()
                            .collect();
                        let retry = scan_with_project_root(&command, &project, &project);
                        assert!(permissions_granted_cover(&retry, &grants),
                            "command={command}, exists={exists}, always={always}, grants={grants:?}, asks={retry:?}");
                    }
                }
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn bash_permissions_roundtrip_readonly_corpus_in_worktree() {
        use crate::access_policy::{AccessOperation, GrantKind};
        use crate::bash_permissions::{scan::scan_with_project_root, PermissionKind};
        use crate::config::{OutsideProject, SandboxMode};

        let scratch = std::env::current_dir()
            .unwrap()
            .join("target/bash-roundtrip");
        std::fs::create_dir_all(&scratch).unwrap();
        let fixture = tempfile::tempdir_in(scratch).unwrap();
        let project = fixture.path().join("project");
        let worktree = project.join("worker");
        let source = fixture.path().join("specimens/two-pass-private-20261025");
        std::fs::create_dir_all(&project).unwrap();
        std::fs::create_dir_all(&source).unwrap();
        std::fs::write(source.join("SHA256SUMS"), "").unwrap();
        let git = |args: &[&str]| {
            let output = std::process::Command::new("git")
                .arg("-C")
                .arg(&project)
                .args([
                    "-c",
                    "user.name=AFT test",
                    "-c",
                    "user.email=test@example.invalid",
                    "-c",
                    "commit.gpgsign=false",
                ])
                .args(args)
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "git {args:?}: {}",
                String::from_utf8_lossy(&output.stderr)
            );
        };
        git(&["init"]);
        git(&["commit", "--allow-empty", "-m", "fixture"]);
        git(&["worktree", "add", "--detach", worktree.to_str().unwrap()]);
        assert!(worktree.join(".git").is_file());
        assert!(std::fs::canonicalize(&worktree)
            .unwrap()
            .starts_with(std::fs::canonicalize(&project).unwrap()));

        // Keep the dynamic cwd and nested status pipeline in both scans.
        // The scanner doesn't know which variables the shell inherits here, so
        // it cannot tell whether assigning to uppercase W changes an exported setting.
        let corpus_command = |name| {
            let copy = format!("cp -R '{}/.' ${name}/corpus-readonly/", source.display());
            let command = format!(
                "{name}='{}'; mkdir -p ${name}/corpus-readonly && {copy} && chmod -R a-w ${name}/corpus-readonly && cd ${name}/corpus-readonly && shasum -a 256 -c SHA256SUMS --quiet && echo ok; cd ${name} && echo \"status lines: $(git status --short | wc -l)\"",
                worktree.display(),
            );
            (copy, command)
        };
        let unreadable = assert_unreadable_bash_scan(&corpus_command("W").1, &project);
        let (copy, command) = corpus_command("w");
        let first = scan_with_project_root(&command, &project, &project);
        let canonical_source = std::fs::canonicalize(&source).unwrap();
        assert!(!canonical_source.starts_with(std::fs::canonicalize(&project).unwrap()));
        let source_pattern = format!("{}/*", canonical_source.display());
        let [target] = unreadable[0].targets.as_slice() else {
            panic!("expected only the literal copy source: {unreadable:?}");
        };
        assert_eq!(target.path, canonical_source);
        assert_eq!(target.operation, AccessOperation::Read);
        assert_eq!(
            unreadable[0].directories,
            Some(crate::bash_permissions::Directories {
                directories: vec![source_pattern.clone()],
                savable_directories: vec![source_pattern.clone()],
            })
        );
        assert!(!permissions_granted_cover(
            &unreadable,
            std::slice::from_ref(&source_pattern)
        ));

        let ctx = spawn_test_context(&project, &fixture.path().join("storage"));
        ctx.update_config(|config| config.sandbox.profile.head = SandboxMode::Off);
        for setting in [
            OutsideProject::Refuse,
            OutsideProject::Ask,
            OutsideProject::Allow,
        ] {
            ctx.update_config(|config| config.file_access.outside_project = setting);
            let mut asks = unreadable.clone();
            match ctx.filter_bash_outside_asks("readonly-corpus", &mut asks, true) {
                Err(error) if setting == OutsideProject::Refuse => {
                    assert_eq!(error.data["code"], "path_outside_root");
                }
                Ok(()) if setting != OutsideProject::Refuse => {
                    assert_generic_unreadable_wire_ask(&asks, "readonly-corpus");
                }
                result => panic!("unexpected result under {setting:?}: {result:?}"),
            }
        }
        assert!(
            first
                .iter()
                .any(|ask| ask.kind == PermissionKind::ExternalDirectory
                    && ask.patterns == [source_pattern.as_str()]
                    && ask.always == [source_pattern.as_str()]
                    && ask
                        .targets
                        .iter()
                        .any(|target| target.path == canonical_source
                            && target.kind == GrantKind::Subtree
                            && target.operation == AccessOperation::Read
                            && target.covers(
                                AccessOperation::Read,
                                &canonical_source.join("SHA256SUMS")
                            ))),
            "the copy source must have an external-directory read ask: {first:?}"
        );
        for resource in [
            "mkdir -p $w/corpus-readonly",
            copy.as_str(),
            "chmod -R a-w $w/corpus-readonly",
            "shasum -a 256 -c SHA256SUMS --quiet",
            "echo ok",
            "echo \"status lines: $(git status --short | wc -l)\"",
            "git status --short",
            "wc -l",
        ] {
            assert!(
                first.iter().any(|ask| ask.kind == PermissionKind::Bash
                    && ask.patterns == [resource]
                    && ask.reason.is_none()),
                "individual command resource missing: {resource}; asks={first:?}"
            );
        }
        assert!(first.iter().any(|ask| ask.kind == PermissionKind::Bash
            && ask.patterns == [command.as_str()]
            && ask.always.is_empty()
            && ask.reason.as_deref()
                == Some(crate::bash_permissions::scan::UNKNOWN_CWD_PERMISSION_REASON)));

        for prefer_always in [false, true] {
            let mut grants = Vec::new();
            let mut retry = first.clone();
            let mut rounds = 0;
            while !permissions_granted_cover(&retry, &grants) {
                assert!(
                    rounds < 2,
                    "permission retry did not settle: {retry:?}; grants={grants:?}"
                );
                for ask in &retry {
                    let approved = if prefer_always && !ask.always.is_empty() {
                        &ask.always
                    } else {
                        &ask.patterns
                    };
                    for grant in approved {
                        if !grants.contains(grant) {
                            grants.push(grant.clone());
                        }
                    }
                }
                rounds += 1;
                retry = scan_with_project_root(&command, &project, &project);
            }
            assert_eq!(rounds, 1, "the approved set must cover the first retry");
            assert!(permissions_granted_cover(&retry, &grants));
        }
    }

    fn assert_unreadable_bash_scan(
        command: &str,
        project: &Path,
    ) -> Vec<crate::bash_permissions::PermissionAsk> {
        let asks = crate::bash_permissions::scan::scan_with_project_root(command, project, project);
        assert_generic_unreadable_wire_ask(&asks, command);
        asks
    }

    fn assert_generic_unreadable_wire_ask(
        asks: &[crate::bash_permissions::PermissionAsk],
        context: &str,
    ) {
        let mut response =
            crate::bash_permissions::permission_required(context, context, asks.to_vec());
        // The folders have their own field. They must not change the ask for the command.
        for ask in response.data["asks"].as_array_mut().unwrap() {
            let ask = ask.as_object_mut().unwrap();
            ask.remove("directories");
            ask.remove("savable_directories");
        }
        assert_eq!(
            response.data["asks"],
            json!([{"kind": "bash", "patterns": ["*"], "always": [], "unreadable": true}]),
            "{context}; asks={asks:?}"
        );
    }

    fn assert_bash_permission_roundtrip(
        command: &str,
        project: &Path,
    ) -> Vec<crate::bash_permissions::PermissionAsk> {
        let first =
            crate::bash_permissions::scan::scan_with_project_root(command, project, project);
        assert!(!first.is_empty(), "the command must actually be scanned");
        for prefer_always in [false, true] {
            let mut grants = Vec::new();
            let mut retry = first.clone();
            let mut rounds = 0;
            while !permissions_granted_cover(&retry, &grants) {
                assert!(
                    rounds < 2,
                    "permission retry did not settle: {retry:?}; grants={grants:?}"
                );
                for ask in &retry {
                    let approved = if prefer_always && !ask.always.is_empty() {
                        &ask.always
                    } else {
                        &ask.patterns
                    };
                    for grant in approved {
                        if !grants.contains(grant) {
                            grants.push(grant.clone());
                        }
                    }
                }
                rounds += 1;
                retry = crate::bash_permissions::scan::scan_with_project_root(
                    command, project, project,
                );
            }
            assert_eq!(rounds, 1, "the granted set must cover the first retry");
        }
        first
    }

    #[cfg(unix)]
    #[test]
    fn bash_permissions_roundtrip_alf_quoted_gate() {
        use crate::bash_permissions::PermissionKind;
        const CHILD_HOME: &str = "AFT_ALF_PERMISSION_TEST_HOME";
        if let Some(home) = std::env::var_os(CHILD_HOME) {
            assert_eq!(std::env::var_os("HOME"), Some(home.clone()));
            let project = PathBuf::from(home).join("fixture-project");
            let command =
                include_str!("../../../aft/tests/fixtures/bash_permissions/alf_quoted_gate.sh");
            assert_unreadable_bash_scan(command, &project);
            // Make the scratch name an ordinary local and end Git's option list
            // before the dynamic path. Keep the quoted heredoc body unchanged.
            let command = command
                .replacen("S=~/fixture-scratch", "s=~/fixture-scratch", 1)
                .replacen(
                    "--detach $S/fixture-s14 HEAD",
                    "--detach -- \"$s/fixture-s14\" HEAD",
                    1,
                )
                .replacen("cd $S/fixture-s14", "cd $s/fixture-s14", 1);
            let asks = assert_bash_permission_roundtrip(&command, &project);
            assert!(
                asks.iter().all(|ask| ask.kind == PermissionKind::Bash),
                "{asks:?}"
            );
            assert_eq!(
                asks.iter().filter(|ask| ask.reason.is_none()).count(),
                8,
                "heredoc commands must remain data: {asks:?}"
            );
            for resource in [
                "set -e",
                "git worktree add -q --detach -- \"$s/fixture-s14\" HEAD",
                "git log --oneline -1",
                "chmod +x .gate-s14.sh",
                "chmod +x /tmp/run-s14.sh",
                "grep -n '^run \\|^wait\\|nats' /tmp/run-s14.sh",
            ] {
                assert!(
                    asks.iter()
                        .any(|ask| ask.patterns == [resource] && ask.reason.is_none()),
                    "outer command missing: {resource}; asks={asks:?}"
                );
            }
            assert!(
                asks.iter().any(|ask| ask.reason.is_none()
                    && (ask.patterns[0] == "cat" || ask.patterns[0].starts_with("cat "))
                    && ask.always == ["cat *"]),
                "outer cat resource missing: {asks:?}"
            );
            assert!(
                asks.iter().any(|ask| ask.patterns[0]
                    .starts_with("sed -e '/^run fixture-lanes-s2/d'")
                    && ask.always == ["sed *"]),
                "outer sed resource missing: {asks:?}"
            );
            assert!(asks.iter().any(|ask| ask.patterns == [command.as_str()]
                && ask.always.is_empty()
                && ask.reason.as_deref()
                    == Some(crate::bash_permissions::scan::UNKNOWN_CWD_PERMISSION_REASON)));
            return;
        }

        // HOME belongs to the child only, so parallel tests cannot observe the
        // fixture's tilde expansion instead of their own environment.
        let scratch = std::env::current_dir()
            .unwrap()
            .join("target/bash-roundtrip");
        std::fs::create_dir_all(&scratch).unwrap();
        let fixture = tempfile::tempdir_in(scratch).unwrap();
        let home = fixture.path().join("home");
        std::fs::create_dir_all(home.join("fixture-project")).unwrap();
        std::fs::create_dir_all(home.join("fixture-scratch")).unwrap();
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "commands::bash::tests::bash_permissions_roundtrip_alf_quoted_gate",
                "--nocapture",
            ])
            .env(CHILD_HOME, &home)
            .env("HOME", &home)
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success(),
            "{stdout}\n{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(
            stdout.contains("1 passed"),
            "the isolated child must run its test: {stdout}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn bash_permissions_roundtrip_unix_temp_aliases() {
        use crate::bash_permissions::PermissionKind;
        use aft_engine::test_bridge::bash_remote::is_system_temp_path;
        let scratch = std::env::current_dir()
            .unwrap()
            .join("target/bash-roundtrip");
        std::fs::create_dir_all(&scratch).unwrap();
        let fixture = tempfile::tempdir_in(scratch).unwrap();
        let project = fixture.path().join("project");
        std::fs::create_dir_all(&project).unwrap();
        let temp = tempfile::tempdir_in("/tmp").unwrap();
        std::fs::write(temp.path().join("existing.txt"), "fixture").unwrap();
        let canonical = std::fs::canonicalize(temp.path()).unwrap();
        let alias = fixture.path().join("tmp-alias");
        std::os::unix::fs::symlink(&canonical, &alias).unwrap();
        assert!(!alias.starts_with(&project));
        assert_eq!(std::fs::canonicalize(&alias).unwrap(), canonical);
        #[cfg(target_os = "macos")]
        assert_eq!(
            std::fs::canonicalize("/tmp").unwrap(),
            PathBuf::from("/private/tmp")
        );
        let private_alias = Path::new("/private/tmp").join(temp.path().file_name().unwrap());
        for directory in [
            temp.path(),
            canonical.as_path(),
            alias.as_path(),
            private_alias.as_path(),
        ] {
            for tail in ["existing.txt", "missing/deep/file.txt"] {
                let path = directory.join(tail);
                assert!(
                    is_system_temp_path(&path),
                    "temporary alias must be recognized: {path:?}"
                );
                let command = format!("chmod +x '{}' && cat '{}'", path.display(), path.display());
                let asks = assert_bash_permission_roundtrip(&command, &project);
                assert!(
                    asks.iter().all(|ask| ask.kind == PermissionKind::Bash),
                    "temp paths must not create external asks: {asks:?}"
                );
            }
        }
        let ordinary = fixture.path().join("not-system-temp/file.txt");
        assert!(!is_system_temp_path(&ordinary));
        let asks = crate::bash_permissions::scan::scan_with_project_root(
            &format!("cat '{}'", ordinary.display()),
            &project,
            &project,
        );
        assert!(asks
            .iter()
            .any(|ask| ask.kind == PermissionKind::ExternalDirectory));
    }

    #[cfg(windows)]
    #[test]
    fn bash_permissions_roundtrip_windows_temp_short_and_long() {
        use crate::bash_permissions::PermissionKind;
        use aft_engine::test_bridge::bash_remote::is_system_temp_path;
        use std::os::windows::ffi::{OsStrExt, OsStringExt};
        use windows_sys::Win32::Storage::FileSystem::GetShortPathNameW;
        let temp = tempfile::Builder::new()
            .prefix("aft permission temp long name ")
            .tempdir()
            .unwrap();
        let long = crate::windows_path::normalize_windows_path(
            &std::fs::canonicalize(temp.path()).unwrap(),
        );
        let input: Vec<u16> = long.as_os_str().encode_wide().chain(Some(0)).collect();
        let size = unsafe { GetShortPathNameW(input.as_ptr(), std::ptr::null_mut(), 0) };
        assert_ne!(
            size,
            0,
            "GetShortPathNameW: {}",
            std::io::Error::last_os_error()
        );
        let mut output = vec![0; size as usize];
        let written = unsafe { GetShortPathNameW(input.as_ptr(), output.as_mut_ptr(), size) };
        assert!(written > 0 && written < size);
        let short = PathBuf::from(std::ffi::OsString::from_wide(&output[..written as usize]));
        if short
            .to_string_lossy()
            .eq_ignore_ascii_case(&long.to_string_lossy())
        {
            assert!(
                std::env::var_os("AFT_TEST_REQUIRE_WINDOWS_SHORT_PATH").is_none(),
                "Windows temp volume did not provide an 8.3 alias"
            );
            eprintln!("skipped: the temp volume does not create 8.3 short names");
            return;
        }
        assert_eq!(
            crate::windows_path::normalize_windows_path(&std::fs::canonicalize(&short).unwrap()),
            long
        );
        std::fs::write(long.join("existing.txt"), "fixture").unwrap();
        let scratch = std::env::current_dir()
            .unwrap()
            .join("target/bash-roundtrip");
        std::fs::create_dir_all(&scratch).unwrap();
        let project = tempfile::tempdir_in(scratch).unwrap();
        for directory in [&short, &long] {
            for tail in ["existing.txt", "missing/deep/file.txt"] {
                let path = directory.join(tail);
                assert!(
                    is_system_temp_path(&path),
                    "temporary alias must be recognized: {path:?}"
                );
                let command = format!("chmod +x '{}' && cat '{}'", path.display(), path.display());
                let asks = assert_bash_permission_roundtrip(&command, project.path());
                assert!(
                    asks.iter().all(|ask| ask.kind == PermissionKind::Bash),
                    "temp paths must not create external asks: {asks:?}"
                );
            }
        }
        println!("Windows temp aliases exercised: {short:?} == {long:?}");
    }

    #[test]
    fn external_approval_coverage_respects_path_and_kind() {
        use crate::access_policy::{AccessGrant, AccessOperation, GrantKind};
        let directory = std::env::current_dir()
            .unwrap()
            .join("target/coverage-fixture");
        let file = directory.join("file.txt");
        let target = AccessGrant {
            path: file.clone(),
            kind: GrantKind::File,
            operation: AccessOperation::Read,
        };
        let exact = file.to_string_lossy().into_owned();
        let folder = format!("{}/*", directory.display());
        assert!(external_approval_covers(&exact, &target));
        assert!(external_approval_covers(&folder, &target));
        assert!(external_approval_covers(
            &folder,
            &AccessGrant {
                path: directory.join("nested/other.txt"),
                ..target.clone()
            }
        ));
        assert!(!external_approval_covers(
            &exact,
            &AccessGrant {
                path: directory.join("sibling.txt"),
                ..target.clone()
            }
        ));
        assert!(!external_approval_covers(
            &exact,
            &AccessGrant {
                kind: GrantKind::Subtree,
                ..target.clone()
            }
        ));
        assert!(external_approval_covers(
            &folder,
            &AccessGrant {
                path: directory.join("nested"),
                kind: GrantKind::Subtree,
                ..target.clone()
            }
        ));
        assert!(!external_approval_covers(
            &folder,
            &AccessGrant {
                path: directory
                    .with_file_name("coverage-fixture-other")
                    .join("file.txt"),
                ..target.clone()
            }
        ));
        assert!(!external_approval_covers("*", &target));
        assert!(!external_approval_covers("cat *", &target));

        let ask = crate::bash_permissions::PermissionAsk {
            kind: crate::bash_permissions::PermissionKind::ExternalDirectory,
            patterns: vec![folder.clone()],
            always: vec![folder.clone()],
            reason: None,
            unreadable: false,
            directories: None,
            copy_budget_only: false,
            targets: vec![target],
        };
        let serialized = serde_json::to_value(&ask).unwrap();
        assert!(
            serialized.get("targets").is_none(),
            "internal targets must not change host prompts"
        );
        let missing: crate::bash_permissions::PermissionAsk =
            serde_json::from_value(serialized).unwrap();
        assert!(
            !permissions_granted_cover(&[missing], &[folder]),
            "unknown targets must fail closed"
        );
    }

    #[cfg(windows)]
    #[test]
    fn external_approval_coverage_normalizes_windows_path_spellings() {
        use crate::access_policy::{AccessGrant, AccessOperation, GrantKind};
        for (plain, verbatim) in [
            (r"D:\a\aft\file.txt", r"\\?\D:\a\aft\file.txt"),
            (r"D:/a/aft/file.txt", r"\\?\d:\a\aft\file.txt"),
            (
                r"\\server\share\folder\file.txt",
                r"\\?\UNC\server\share\folder\file.txt",
            ),
        ] {
            for (approved, requested) in [(plain, verbatim), (verbatim, plain)] {
                let target = AccessGrant {
                    path: PathBuf::from(requested),
                    kind: GrantKind::File,
                    operation: AccessOperation::Read,
                };
                let original = target.clone();
                assert!(
                    external_approval_covers(approved, &target),
                    "file: {approved} -> {requested}"
                );
                let folder = format!("{}/*", Path::new(approved).parent().unwrap().display());
                assert!(
                    external_approval_covers(&folder, &target),
                    "folder: {folder} -> {requested}"
                );
                assert!(!external_approval_covers(
                    approved,
                    &AccessGrant {
                        kind: GrantKind::Subtree,
                        ..target.clone()
                    }
                ));
                assert!(!external_approval_covers(
                    approved,
                    &AccessGrant {
                        path: target.path.with_file_name("other.txt"),
                        ..target.clone()
                    }
                ));
                assert!(!external_approval_covers(
                    &folder,
                    &AccessGrant {
                        path: target
                            .path
                            .parent()
                            .unwrap()
                            .with_file_name("other-folder")
                            .join("file.txt"),
                        ..target.clone()
                    }
                ));
                assert_eq!(
                    target, original,
                    "comparison must preserve the requested spelling"
                );
            }
        }
    }

    #[test]
    fn powershell_commands_require_approval_without_posix_scanning() {
        // `cat` is a POSIX rewrite candidate, but PowerShell has its own syntax
        // and aliases. The request must remain an explicit permission ask.
        let asks = conservative_powershell_permission_asks("cat $env:USERPROFILE\\secret.txt");
        assert_eq!(asks.len(), 1);
        assert_eq!(asks[0].patterns, ["cat $env:USERPROFILE\\secret.txt"]);
    }

    #[cfg(unix)]
    #[test]
    fn duplicate_running_bash_from_other_root_is_not_warned_about() {
        let root = tempfile::tempdir().unwrap();
        let other_root = tempfile::tempdir().unwrap();
        let storage = tempfile::tempdir().unwrap();
        let ctx = spawn_test_context(root.path(), storage.path());
        let first_request = spawn_test_request("duplicate-root-first", "sleep 30", true);
        let first = handle(&first_request, &ctx);
        assert!(first.success, "{:?}", first.data);

        // Keep the registry and its active task, but move this request to a
        // different project root while deliberately retaining the same cwd.
        ctx.update_config(|config| config.project_root = Some(other_root.path().to_path_buf()));
        let mut other_root_request = spawn_test_request("duplicate-other-root", "sleep 30", true);
        other_root_request.params["params"]["workdir"] = serde_json::json!(root.path());
        let response = handle(&other_root_request, &ctx);
        assert!(response.success, "{:?}", response.data);
        assert!(response.data.get("_bash_duplicate_warning").is_none());

        stop_spawned_test_task(&ctx, &first);
        stop_spawned_test_task(&ctx, &response);
    }

    #[cfg(unix)]
    #[test]
    fn duplicate_running_bash_uses_resolved_relative_workdir() {
        let root = tempfile::tempdir().unwrap();
        let storage = tempfile::tempdir().unwrap();
        let subdir = root.path().join("subdir");
        std::fs::create_dir(&subdir).unwrap();
        let ctx = spawn_test_context(root.path(), storage.path());
        ctx.update_config(|config| config.sandbox.profile.head = crate::config::SandboxMode::Off);
        let mut first_request = spawn_test_request("duplicate-absolute", "sleep 30", true);
        first_request.params["params"]["workdir"] = json!(subdir);
        let first = handle(&first_request, &ctx);
        assert!(first.success, "{:?}", first.data);

        let mut second_request = spawn_test_request("duplicate-relative", "sleep 30", true);
        second_request.params["params"]["workdir"] = json!("subdir");
        let second = handle(&second_request, &ctx);
        stop_spawned_test_task(&ctx, &first);
        stop_spawned_test_task(&ctx, &second);

        assert!(second.success, "{:?}", second.data);
        let warning = second.data["_bash_duplicate_warning"].as_str().unwrap();
        assert!(
            warning.contains(first.data["task_id"].as_str().unwrap()),
            "{warning}"
        );
    }

    // Command rewriting resolves relative paths against the project root, so it
    // must only run when the effective workdir IS the project root — otherwise a
    // rewritten `echo hi >> notes.txt` with workdir=subdir writes the wrong file.
    #[test]
    fn workdir_gate_matches_root_and_rejects_subdir() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let sub = root.join("subdir");
        std::fs::create_dir_all(&sub).unwrap();
        let ctx = ctx_with_root(root);

        // Project root itself matches (incl. /var↔/private/var symlink alias via
        // canonicalize).
        assert!(workdir_matches_project_root(root, &ctx));
        assert!(workdir_matches_project_root(
            &std::fs::canonicalize(root).unwrap(),
            &ctx
        ));
        // A real subdirectory must NOT match → rewrite is skipped, native bash runs.
        assert!(!workdir_matches_project_root(&sub, &ctx));
    }

    #[test]
    fn resolved_workdir_preserves_absolute_paths_and_gates_rewrites() {
        let project = tempfile::tempdir().unwrap();
        let other = tempfile::tempdir().unwrap();
        std::fs::create_dir(project.path().join("sub")).unwrap();
        let ctx = ctx_with_root(project.path());
        assert_eq!(resolve_workdir(None, &ctx), project.path());
        assert_eq!(resolve_workdir(Some(other.path()), &ctx), other.path());
        assert!(workdir_matches_project_root(
            &resolve_workdir(Some(Path::new(".")), &ctx),
            &ctx
        ));
        assert!(!workdir_matches_project_root(
            &resolve_workdir(Some(Path::new("sub")), &ctx),
            &ctx
        ));
    }

    /// Issue #27: `WindowsShell::args` must produce shell-appropriate flags.
    /// PowerShell variants need `-Command <string>`; cmd.exe needs `/D /C
    /// <string>`. Mixing these up would make the spawned shell ignore the
    /// command or interpret it as a parameter to the wrong cmdlet.
    #[cfg(windows)]
    #[test]
    fn windows_shell_args_match_each_shells_invocation_contract() {
        let cmd = "echo hello";
        let pwsh_args =
            aft_engine::test_bridge::bash_remote::windows_shell_args(&WindowsShell::Pwsh, cmd);
        assert!(
            pwsh_args.contains(&"-Command"),
            "pwsh args missing -Command: {pwsh_args:?}"
        );
        assert!(pwsh_args.contains(&cmd), "pwsh args missing command body");
        assert!(
            pwsh_args.contains(&"-NonInteractive"),
            "pwsh args missing -NonInteractive (would hang on prompts)"
        );

        let ps_args = aft_engine::test_bridge::bash_remote::windows_shell_args(
            &WindowsShell::Powershell,
            cmd,
        );
        assert_eq!(
            pwsh_args, ps_args,
            "pwsh and powershell share the same arg set"
        );

        let cmd_args =
            aft_engine::test_bridge::bash_remote::windows_shell_args(&WindowsShell::Cmd, cmd);
        assert_eq!(
            cmd_args,
            vec!["/D", "/C", cmd],
            "cmd.exe must use /D /C contract"
        );
        assert!(
            !cmd_args.contains(&"-Command"),
            "cmd args must not leak PowerShell flags: {cmd_args:?}"
        );
    }

    /// Each shell's binary name must match what `Command::new` expects on
    /// Windows. Bare names rely on PATH lookup; `.exe` suffix is mandatory
    /// for cross-compatibility with `which::which()` probing.
    #[cfg(windows)]
    #[test]
    fn windows_shell_binary_names_have_exe_suffix() {
        assert_eq!(
            aft_engine::test_bridge::bash_remote::windows_shell_binary(&WindowsShell::Pwsh),
            "pwsh.exe"
        );
        assert_eq!(
            aft_engine::test_bridge::bash_remote::windows_shell_binary(&WindowsShell::Powershell),
            "powershell.exe"
        );
        assert_eq!(
            aft_engine::test_bridge::bash_remote::windows_shell_binary(&WindowsShell::Cmd),
            "cmd.exe"
        );
    }

    /// Issue #27 P2 test gap: foreground retry path. When the first
    /// candidate returns NotFound at runtime spawn time, the loop must
    /// move to the next candidate. The first SUCCESSFUL spawn wins.
    /// Uses the generic `try_spawn_with_fallback` so the test runs on
    /// macOS/Linux dev machines without a real Windows spawn.
    #[test]
    fn try_spawn_with_fallback_retries_on_notfound_until_success() {
        use aft_engine::test_bridge::bash_remote::WindowsShell;
        use std::cell::RefCell;
        use std::io::{Error, ErrorKind};

        let candidates = [
            WindowsShell::Pwsh,
            WindowsShell::Powershell,
            WindowsShell::Cmd,
        ];
        let attempts: RefCell<Vec<WindowsShell>> = RefCell::new(Vec::new());

        let result: Result<&'static str, String> = try_spawn_with_fallback(&candidates, |shell| {
            attempts.borrow_mut().push(shell.clone());
            match shell {
                WindowsShell::Pwsh | WindowsShell::Powershell => {
                    Err(Error::new(ErrorKind::NotFound, "blocked"))
                }
                WindowsShell::Cmd => Ok("ok-from-cmd"),
                WindowsShell::Posix(_) => unreachable!("test fixture has no Posix shell"),
            }
        });

        assert_eq!(result, Ok("ok-from-cmd"));
        assert_eq!(
            attempts.into_inner(),
            vec![
                WindowsShell::Pwsh,
                WindowsShell::Powershell,
                WindowsShell::Cmd,
            ],
            "retry loop must walk candidates in order until one succeeds"
        );
    }

    /// Issue #27 P2 test gap: short-circuit on first success. When pwsh
    /// spawns successfully, the loop must NOT call try_one for the
    /// remaining candidates — that would waste resources and could double-
    /// spawn shells.
    #[test]
    fn try_spawn_with_fallback_stops_at_first_success() {
        use aft_engine::test_bridge::bash_remote::WindowsShell;
        use std::cell::RefCell;

        let candidates = [
            WindowsShell::Pwsh,
            WindowsShell::Powershell,
            WindowsShell::Cmd,
        ];
        let attempts: RefCell<usize> = RefCell::new(0);

        let result: Result<u32, String> = try_spawn_with_fallback(&candidates, |_shell| {
            *attempts.borrow_mut() += 1;
            Ok(42)
        });

        assert_eq!(result, Ok(42));
        assert_eq!(
            attempts.into_inner(),
            1,
            "first success must short-circuit; later candidates not attempted"
        );
    }

    /// Issue #27 P2 test gap: non-NotFound errors return immediately.
    /// PermissionDenied, OutOfMemory, etc. are not remediated by trying a
    /// different shell — those would just fail in the same way. Returning
    /// early avoids wasted work and surfaces the real error.
    #[test]
    fn try_spawn_with_fallback_returns_immediately_on_non_notfound_error() {
        use aft_engine::test_bridge::bash_remote::WindowsShell;
        use std::cell::RefCell;
        use std::io::{Error, ErrorKind};

        let candidates = [
            WindowsShell::Pwsh,
            WindowsShell::Powershell,
            WindowsShell::Cmd,
        ];
        let attempts: RefCell<Vec<WindowsShell>> = RefCell::new(Vec::new());

        let result: Result<&'static str, String> = try_spawn_with_fallback(&candidates, |shell| {
            attempts.borrow_mut().push(shell.clone());
            Err(Error::new(ErrorKind::PermissionDenied, "denied by ACL"))
        });

        assert!(result.is_err(), "PermissionDenied must error out");
        let err = result.unwrap_err();
        assert!(
            err.contains("pwsh.exe"),
            "error must name the failing shell: {err}"
        );
        assert!(
            err.contains("denied by ACL"),
            "error must include underlying io error: {err}"
        );
        assert_eq!(
            attempts.into_inner(),
            vec![WindowsShell::Pwsh],
            "non-NotFound must NOT retry with later candidates"
        );
    }

    /// Issue #27 P2 test gap: all candidates fail with NotFound. This is
    /// the worst case where no shell on the system is reachable — the
    /// final error must include the candidate list so users debugging
    /// issue #27-class problems can see what was attempted.
    #[test]
    fn try_spawn_with_fallback_reports_all_candidates_when_none_succeed() {
        use aft_engine::test_bridge::bash_remote::WindowsShell;
        use std::io::{Error, ErrorKind};

        let candidates = [WindowsShell::Pwsh, WindowsShell::Cmd];

        let result: Result<&'static str, String> = try_spawn_with_fallback(&candidates, |_shell| {
            Err(Error::new(ErrorKind::NotFound, "no shell"))
        });

        assert!(result.is_err());
        let err = result.unwrap_err();
        assert!(
            err.contains("pwsh.exe"),
            "error must list pwsh.exe candidate: {err}"
        );
        assert!(
            err.contains("cmd.exe"),
            "error must list cmd.exe candidate: {err}"
        );
        assert!(
            err.contains("no Windows shell could be spawned"),
            "error message must indicate exhaustion: {err}"
        );
    }

    /// Edge case: empty candidate list. Should return an error mentioning
    /// "no candidates were attempted" rather than panic on empty iteration.
    #[test]
    fn try_spawn_with_fallback_handles_empty_candidates_list() {
        use aft_engine::test_bridge::bash_remote::WindowsShell;

        let candidates: [WindowsShell; 0] = [];
        let result: Result<&'static str, String> = try_spawn_with_fallback(&candidates, |_shell| {
            panic!("try_one must not be called for empty candidates")
        });

        assert!(result.is_err());
        let err = result.unwrap_err();
        assert!(
            err.contains("no candidates were attempted"),
            "empty list must report no-attempt error: {err}"
        );
    }

    fn spawn_test_context(project_root: &Path, storage_dir: &Path) -> AppContext {
        crate::test_context(
            Box::new(crate::parser::TreeSitterProvider::new()),
            crate::config::Config {
                project_root: Some(project_root.to_path_buf()),
                storage_dir: Some(storage_dir.to_path_buf()),
                experimental_bash_background: true,
                ..crate::config::Config::default()
            },
        )
    }

    #[test]
    fn local_secret_sudo_is_unknown_while_off_before_any_spawn() {
        let root = tempfile::tempdir().unwrap();
        let storage = tempfile::tempdir().unwrap();
        let marker = root.path().join("spawned");
        let ctx = spawn_test_context(root.path(), storage.path());
        let mut req = spawn_test_request("sudo-off", &format!("touch {}", marker.display()), false);
        req.params["params"]["sudo"] =
            json!({"purpose":"Install", "expects":"Installed", "undoable":"yes"});
        let response = handle(&req, &ctx);
        assert!(!response.success);
        assert_eq!(response.data["code"], "invalid_request");
        assert_eq!(
            response.data["message"],
            "argument is absent from the served schema"
        );
        assert_eq!(response.data["detail"], json!({"field":"sudo"}));
        assert!(!marker.exists());
        ctx.update_config(crate::local_secret::setting::enable_for_test);
        req.params["params"]["command"] = json!(42);
        let response = handle(&req, &ctx);
        assert!(response.data["message"]
            .as_str()
            .unwrap()
            .starts_with("bash: invalid params:"));
        assert!(!marker.exists());
    }

    fn with_local_secret_head<R>(root: &Path, run: impl FnOnce() -> R) -> R {
        let stamp = serde_json::from_value(json!({
            "owner": {"kind": "reserved", "module_id": "prefrontal-core"},
            "ref": "local-secret-head", "scope_epoch": 7, "kind": "head",
            "owner_authorized": true, "attributes": {"agent_id": "local-secret-head"}
        }))
        .unwrap();
        use aft_net::secret::{call_context, CallScopes, EligibilityForm, SecretScope};
        let scope = SecretScope::from_stamp(&stamp);
        let _identity = call_context::install_identity(
            Some((root.to_path_buf(), "sandbox-spawn-test".into())),
            Some(scope.clone()),
        );
        let _scopes = call_context::SecretScopeGuard::install(Some(Ok((
            CallScopes {
                authorization: scope.clone(),
                lifetime: scope,
            },
            EligibilityForm::DirectHead,
        ))));
        run()
    }

    #[test]
    fn local_secret_reserved_request_names_are_checked_before_config_merge_or_spawn() {
        let root = tempfile::tempdir().unwrap();
        let storage = tempfile::tempdir().unwrap();
        let marker = root.path().join("spawned");
        let ctx = spawn_test_context(root.path(), storage.path());
        ctx.update_config(|config| {
            crate::local_secret::setting::enable_for_test(config);
            config
                .bash
                .env
                .insert("SSH_AUTH_SOCK".into(), "configured-agent".into());
        });
        with_local_secret_head(root.path(), || {
            for background in [false, true] {
                for name in [
                    "SUDO_ASKPASS",
                    "SSH_AUTH_SOCK",
                    "GIT_CONFIG_COUNT",
                    "git_config_key_0",
                ] {
                    let mut req = spawn_test_request(
                        "reserved",
                        &format!("touch {}", marker.display()),
                        background,
                    );
                    req.params["params"]["env"] =
                        json!({name: "caller-value", "LD_PRELOAD": "also-blocked"});
                    let response = handle(&req, &ctx);
                    assert!(!response.success);
                    assert_eq!(response.data["code"], "secret_env_reserved");
                    assert_eq!(response.data["message"], format!("{name} is set by AFT for approved secrets and cannot be passed in `env`; the command did not run."));
                    assert!(!marker.exists());
                }
            }
        });
    }

    #[test]
    fn local_secret_ineligible_requests_keep_the_existing_environment_gate() {
        let root = tempfile::tempdir().unwrap();
        let storage = tempfile::tempdir().unwrap();
        let ctx = spawn_test_context(root.path(), storage.path());
        let mut req = spawn_test_request("env-golden", "printf unchanged", false);
        req.params["params"]["env"] = json!({"git_config_key_0": "old-key"});
        // The unchanged handler returns these exact bytes before creating a task.
        let golden = br#"{"id":"env-golden","success":false,"code":"blocked_env_var","message":"bash env contains blocked variable: git_config_key_0"}"#;
        with_local_secret_head(root.path(), || {
            assert_eq!(serde_json::to_vec(&handle(&req, &ctx)).unwrap(), golden);
        });
        ctx.update_config(crate::local_secret::setting::enable_for_test);
        // No installed route is still an ordinary call, not a helper call.
        assert_eq!(serde_json::to_vec(&handle(&req, &ctx)).unwrap(), golden);
    }

    #[cfg(unix)]
    #[test]
    fn local_secret_off_and_ineligible_calls_preserve_the_configured_child_environment() {
        let root = tempfile::tempdir().unwrap();
        let storage = tempfile::tempdir().unwrap();
        let ctx = spawn_test_context(root.path(), storage.path());
        // bash.env refuses SUDO_ASKPASS whatever the local-secret setting, so
        // only names a user can configure are compared here.
        ctx.update_config(|config| {
            config.bash.env.extend([
                ("SSH_AUTH_SOCK".into(), "golden-user-agent".into()),
                ("ORDINARY_LOCAL_ENV".into(), "configured-default".into()),
            ]);
        });
        let mut req = spawn_test_request(
            "env-unchanged",
            "printf '%s|%s\\n' \"$SSH_AUTH_SOCK\" \"$ORDINARY_LOCAL_ENV\"",
            true,
        );
        req.params["params"]["env"] = json!({"ORDINARY_LOCAL_ENV": "caller-wins"});
        let before = with_local_secret_head(root.path(), || {
            bash_output_for_test(&ctx, root.path(), &req, false)
        });
        assert_eq!(before, "golden-user-agent|caller-wins\n");
        ctx.update_config(crate::local_secret::setting::enable_for_test);
        let after = bash_output_for_test(&ctx, root.path(), &req, false);
        assert_eq!(after.as_bytes(), before.as_bytes());
    }

    #[cfg(unix)]
    #[test]
    fn local_proxy_feature_off_environment_is_golden_and_eligible_calls_get_git_only_config() {
        let root = tempfile::tempdir().unwrap();
        let storage = tempfile::tempdir().unwrap();
        let ctx = spawn_test_context(root.path(), storage.path());
        ctx.update_config(|config| {
            config.git.co_author = "off".into();
            config
                .bash
                .env
                .extend([("HTTPS_PROXY".into(), "golden-non-git-proxy".into())]);
        });
        let command = "printf '%s|%s|%s|%s|%s|%s|%s\\n' \"${GIT_CONFIG_COUNT-unset}\" \"$GIT_CONFIG_KEY_0\" \"$GIT_CONFIG_VALUE_0\" \"${GIT_CONFIG_KEY_1-unset}\" \"${GIT_CONFIG_KEY_2-unset}\" \"${GIT_ASKPASS-unset}\" \"$HTTPS_PROXY\"; if test \"$GIT_CONFIG_KEY_1\" = http.sslCAInfo; then test -r \"$GIT_CONFIG_VALUE_1\" || exit 3; fi";
        for background in [false, true] {
            let req = spawn_test_request("git-proxy-env", command, background);
            let before = with_local_secret_head(root.path(), || {
                bash_output_for_test(&ctx, root.path(), &req, false)
            });
            assert_eq!(before, "unset|||unset|unset|unset|golden-non-git-proxy\n");
            ctx.update_config(crate::local_secret::setting::enable_for_test);
            assert_eq!(bash_output_for_test(&ctx, root.path(), &req, false), before);
            let enabled = with_local_secret_head(root.path(), || {
                bash_output_for_test(&ctx, root.path(), &req, false)
            });
            assert!(enabled.starts_with("5|http.proxy|http://"), "{enabled}");
            assert!(
                enabled.ends_with("|http.sslCAInfo|credential.helper|unset|golden-non-git-proxy\n"),
                "{enabled}"
            );
            ctx.update_config(|config| config.secrets = Default::default());
        }
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn local_proxy_strict_seatbelt_call_reads_but_cannot_write_its_bundle() {
        let root = tempfile::tempdir().unwrap();
        let storage = tempfile::tempdir().unwrap();
        let launcher =
            cortexkit_test_support::cargo_profile_dir_of(&std::env::current_exe().unwrap())
                .unwrap()
                .join("aft");
        assert!(
            launcher.is_file(),
            "build the native aft launcher before this test"
        );
        let _launcher =
            crate::sandbox_spawn::install_sandbox_launcher_for_test(root.path(), launcher);
        let ctx = spawn_test_context(root.path(), storage.path());
        ctx.update_config(|config| {
            config.git.co_author = "off".into();
            crate::local_secret::setting::enable_for_test(config);
            config.sandbox.profile.head = crate::config::SandboxMode::Strict;
        });
        let req = spawn_test_request("git-proxy-seatbelt", "IFS= read -r first < \"$GIT_CONFIG_VALUE_1\" || exit 3; test \"$first\" = '-----BEGIN CERTIFICATE-----' || exit 4; if { printf x >> \"$GIT_CONFIG_VALUE_1\"; } 2>/dev/null; then exit 5; fi; printf 'strict-bundle-readable-and-readonly\\n'", false);
        let output = with_local_secret_head(root.path(), || {
            bash_output_for_test(&ctx, root.path(), &req, false)
        });
        assert_eq!(output, "strict-bundle-readable-and-readonly\n");
    }

    #[cfg(unix)]
    #[test]
    fn local_secret_daemon_agent_is_upstream_only_on_unsandboxed_calls() {
        const CHILD: &str = "AFT_LOCAL_SECRET_CHILD_ENV_TEST_CHILD";
        const DAEMON: &str = "local-secret-ambient-daemon-agent";
        if std::env::var_os(CHILD).is_none() {
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "commands::bash::tests::local_secret_daemon_agent_is_upstream_only_on_unsandboxed_calls",
                    "--nocapture",
                ])
                .env(CHILD, "1")
                .env("SSH_AUTH_SOCK", DAEMON)
                .output()
                .unwrap();
            assert!(output.status.success(), "{output:?}");
            assert!(
                String::from_utf8_lossy(&output.stdout).contains("1 passed;"),
                "{output:?}"
            );
            return;
        }
        let root = tempfile::tempdir().unwrap();
        let storage = tempfile::tempdir().unwrap();
        let ctx = spawn_test_context(root.path(), storage.path());
        ctx.update_config(|config| {
            config.sandbox.profile.head = crate::config::SandboxMode::Off;
            config.sandbox.profile.worker = crate::config::SandboxMode::Off;
            config
                .bash
                .project_env
                .insert("SSH_AUTH_SOCK".into(), "untrusted-project-agent".into());
        });
        let command =
            "printf 'present:%s value:%s' \"${SSH_AUTH_SOCK+x}\" \"${SSH_AUTH_SOCK-unset}\"";
        let req = spawn_test_request("ambient-env", command, true);
        let before = with_local_secret_head(root.path(), || {
            bash_output_for_test(&ctx, root.path(), &req, false)
        });
        assert_eq!(before, format!("present:x value:{DAEMON}"));
        ctx.update_config(crate::local_secret::setting::enable_for_test);
        let ineligible = bash_output_for_test(&ctx, root.path(), &req, false);
        assert_eq!(ineligible.as_bytes(), before.as_bytes());
        with_local_secret_head(root.path(), || {
            let decision =
                crate::local_secret::eligibility::decide(&ctx.config(), false, false, false);
            assert_eq!(
                decision
                    .eligible()
                    .unwrap()
                    .upstream_ssh_auth_sock
                    .as_deref(),
                Some(DAEMON)
            );
            for background in [false, true] {
                let req = spawn_test_request("ambient-env-eligible", command, background);
                let output = bash_output_for_test(&ctx, root.path(), &req, false);
                assert!(output.starts_with("present:x value:"), "{output}");
                assert!(output.contains("/aft-secret-"), "{output}");
                assert!(output.ends_with("/agent.sock"), "{output}");
                assert!(!output.contains(DAEMON), "{output}");
            }
            ctx.update_config(|config| {
                config
                    .bash
                    .env
                    .insert("SSH_AUTH_SOCK".into(), "explicit-user-agent".into());
            });
            let decision =
                crate::local_secret::eligibility::decide(&ctx.config(), false, false, false);
            assert_eq!(
                decision
                    .eligible()
                    .unwrap()
                    .upstream_ssh_auth_sock
                    .as_deref(),
                Some("explicit-user-agent")
            );
            let output = bash_output_for_test(&ctx, root.path(), &req, false);
            assert!(output.contains("/aft-secret-"), "{output}");
            assert!(!output.contains("explicit-user-agent"), "{output}");
        });
    }

    #[cfg(unix)]
    #[test]
    fn local_secret_configured_helper_names_never_reach_an_eligible_child() {
        let root = tempfile::tempdir().unwrap();
        let storage = tempfile::tempdir().unwrap();
        let ctx = spawn_test_context(root.path(), storage.path());
        ctx.update_config(|config| {
            crate::local_secret::setting::enable_for_test(config);
            config.bash.env.extend([
                (
                    "SSH_AUTH_SOCK".into(),
                    "configured-user-agent-must-stay-in-aft".into(),
                ),
                (
                    "SUDO_ASKPASS".into(),
                    "configured-askpass-must-not-run".into(),
                ),
                (
                    "git_config_custom".into(),
                    "configured-git-entry-must-not-apply".into(),
                ),
                ("ORDINARY_LOCAL_ENV".into(), "kept".into()),
            ]);
        });
        for background in [false, true] {
            let req = spawn_test_request("helper-env", "test -S \"$SSH_AUTH_SOCK\" && test \"${SUDO_ASKPASS-}\" != configured-askpass-must-not-run && test \"${git_config_custom-}\" != configured-git-entry-must-not-apply && printf 'ordinary:%s\\n' \"$ORDINARY_LOCAL_ENV\"", background);
            with_local_secret_head(root.path(), || {
                let decision =
                    crate::local_secret::eligibility::decide(&ctx.config(), false, false, false);
                assert_eq!(
                    decision
                        .eligible()
                        .unwrap()
                        .upstream_ssh_auth_sock
                        .as_deref(),
                    Some("configured-user-agent-must-stay-in-aft")
                );
                let output = bash_output_for_test(&ctx, root.path(), &req, false);
                assert!(output.contains("ordinary:kept"), "{output}");
                assert!(
                    !output.contains("configured-user-agent-must-stay-in-aft"),
                    "{output}"
                );
            });
        }
    }

    fn spawn_test_request(id: &str, command: &str, background: bool) -> RawRequest {
        serde_json::from_value(json!({
            "id": id,
            "command": "bash",
            "session_id": "sandbox-spawn-test",
            "params": {
                "command": command,
                "background": background,
                "compressed": false,
            },
        }))
        .unwrap()
    }

    #[cfg(unix)]
    #[test]
    fn relative_workdir_executes_in_project_subdirectory() {
        let project = tempfile::tempdir().unwrap();
        let storage = tempfile::tempdir().unwrap();
        let sub = project.path().join("bash-relative-workdir");
        std::fs::create_dir(&sub).unwrap();
        let mut config = crate::config::Config {
            project_root: Some(project.path().into()),
            storage_dir: Some(storage.path().into()),
            ..crate::config::Config::default()
        };
        config.sandbox.profile.head = crate::config::SandboxMode::Off;
        let ctx = crate::test_context(Box::new(crate::parser::TreeSitterProvider::new()), config);
        let mut request = spawn_test_request(
            "relative-workdir",
            "printf relative-cwd-ok > marker.txt",
            false,
        );
        request.params["params"]["workdir"] = json!("bash-relative-workdir");
        let launched = handle(&request, &ctx);
        assert!(launched.success, "spawn failed: {:?}", launched.data);
        let task_id = launched.data["task_id"].as_str().unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
        loop {
            let snapshot = ctx
                .bash_background()
                .status(
                    task_id,
                    "sandbox-spawn-test",
                    Some(project.path()),
                    Some(storage.path()),
                    0,
                )
                .unwrap();
            if snapshot.info.status.is_terminal() {
                assert_eq!(snapshot.exit_code, Some(0));
                break;
            }
            assert!(std::time::Instant::now() < deadline, "task did not finish");
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert_eq!(
            std::fs::read(sub.join("marker.txt")).unwrap(),
            b"relative-cwd-ok"
        );
        assert!(!project.path().join("marker.txt").exists());
    }

    #[test]
    fn split_cache_root_bash_launch_persists_the_real_task_under_durable_storage() {
        let project = tempfile::tempdir().unwrap();
        let storage = tempfile::tempdir().unwrap();
        let cache = tempfile::tempdir().unwrap();
        let mut config = crate::config::Config {
            project_root: Some(project.path().to_path_buf()),
            storage_dir: Some(storage.path().to_path_buf()),
            cache_dir: Some(cache.path().to_path_buf()),
            experimental_bash_background: true,
            ..Default::default()
        };
        assert!(
            aft_engine::test_bridge::display_data::reader_floor::prepare_cache_root_for_test(
                &mut config
            )
            .is_none()
        );
        let artifacts = crate::root_cache::cache_root(&config);
        let ctx = crate::test_context(Box::new(crate::parser::TreeSitterProvider::new()), config);
        crate::sandbox_spawn::install_sandbox_spawn_test_seam(project.path().to_path_buf());
        let response = handle(
            &spawn_test_request("split-root-task", "echo durable-task", true),
            &ctx,
        );
        crate::sandbox_spawn::clear_sandbox_spawn_test_seam(project.path());
        assert!(response.success, "{response:?}");
        let task_id = response.data["task_id"].as_str().unwrap();
        let root = crate::bash_background::task_storage_dir(&ctx);
        assert_eq!(root, storage.path());
        let task =
            crate::bash_background::persistence::resolve_task(&root, "sandbox-spawn-test", task_id)
                .unwrap();
        assert!(task.paths.json.is_file());
        assert!(task.paths.json.starts_with(storage.path()));
        assert!(!artifacts.join("bash-tasks").exists());
        stop_spawned_test_task(&ctx, &response);
    }

    #[test]
    fn synthetic_load_role_gate_refuses_worker_not_head() {
        use crate::sandbox_spawn::SpawnPlan;
        use aft_engine::test_bridge::bash_remote::with_spawn_plan_for_test;

        let project = tempfile::tempdir().unwrap();
        let storage = tempfile::tempdir().unwrap();
        let ctx = spawn_test_context(project.path(), storage.path());
        // A refusing spawn seam keeps this test safe even when the load guard is
        // removed: no real load generator is ever launched by either role.
        for background in [false, true] {
            let mut request = spawn_test_request("synthetic-load", "yes > /dev/null &", background);
            request.params[crate::protocol::WORKER_SESSION_FIELD] = json!(true);
            let worker =
                with_spawn_plan_for_test(SpawnPlan::refused_for_test("test_no_execution"), || {
                    handle(&request, &ctx)
                });
            assert!(!worker.success);
            assert_eq!(worker.data["code"], "synthetic_load_refused");
            assert_eq!(
                worker.data["message"].as_str(),
                Some("synthetic CPU load is not allowed on shared machines, local or remote; prove the mechanism deterministically instead")
            );

            request.params[crate::protocol::WORKER_SESSION_FIELD] = json!(false);
            let head =
                with_spawn_plan_for_test(SpawnPlan::refused_for_test("test_no_execution"), || {
                    handle(&request, &ctx)
                });
            assert_eq!(head.data["code"], "test_no_execution");

            // Both PowerShell selectors bypass the POSIX-only guard, whether
            // PowerShell is installed locally or not. The spawn seam still
            // prevents execution if it is installed and permission is granted.
            request.params[crate::protocol::WORKER_SESSION_FIELD] = json!(true);
            for dedicated_route in [false, true] {
                request.command = if dedicated_route {
                    "powershell"
                } else {
                    "bash"
                }
                .to_string();
                request.params["params"]["shell"] = json!("powershell");
                let powershell = with_spawn_plan_for_test(
                    SpawnPlan::refused_for_test("test_no_execution"),
                    || handle(&request, &ctx),
                );
                assert_ne!(powershell.data["code"], "synthetic_load_refused");
            }
        }
    }

    fn stop_spawned_test_task(ctx: &AppContext, response: &Response) {
        if let Some(task_id) = response
            .data
            .get("task_id")
            .and_then(serde_json::Value::as_str)
        {
            let _ = ctx.bash_background().kill(task_id, "sandbox-spawn-test");
        }
    }

    #[cfg(unix)]
    #[test]
    fn bash_db_hints_real_missing_column_trailer() {
        let project = tempfile::tempdir().unwrap();
        let storage = tempfile::tempdir().unwrap();
        let created = std::process::Command::new("sqlite3")
            .arg(project.path().join("store.db"))
            .arg("CREATE TABLE tasks(id TEXT, kind TEXT);")
            .status()
            .expect("sqlite3 must be installed for schema hint tests");
        assert!(created.success());
        let ctx = spawn_test_context(project.path(), storage.path());
        let request = spawn_test_request(
            "db-hint",
            "sqlite3 store.db 'SELECT substrate FROM tasks'",
            false,
        );
        let launched = handle(&request, &ctx);
        assert!(launched.success, "{:?}", launched.data);
        let task_id = launched.data["task_id"].as_str().unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
        loop {
            let snapshot = ctx
                .bash_background()
                .status(
                    task_id,
                    "sandbox-spawn-test",
                    Some(project.path()),
                    Some(storage.path()),
                    8192,
                )
                .unwrap();
            if snapshot.info.status.is_terminal() {
                assert!(
                    snapshot.output_preview.contains("[aft: no column"),
                    "{}",
                    snapshot.output_preview
                );
                assert!(
                    snapshot
                        .output_preview
                        .contains("tasks: id TEXT, kind TEXT"),
                    "{}",
                    snapshot.output_preview
                );
                break;
            }
            assert!(std::time::Instant::now() < deadline);
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    }

    /// A foreground bash that hits its timeout is reported to a status
    /// poller as `timed_out` with exit code 124 and the kill's exit marker,
    /// even when the poll lands while the timeout kill is still signaling the
    /// process group (held there by the kill's test gate): `bash_status`
    /// waits for the kill's outcome rather than answering `killing`.
    #[cfg(unix)]
    #[test]
    fn foreground_timeout_status_is_timed_out_with_the_exit_marker() {
        let project = tempfile::tempdir().unwrap();
        let storage = tempfile::tempdir().unwrap();
        let ctx = spawn_test_context(project.path(), storage.path());
        let mut request = spawn_test_request("fg-timeout", "sleep 5", false);
        request.params["params"]["timeout"] = json!(100);
        let launched = handle(&request, &ctx);
        assert!(launched.success, "spawn failed: {:?}", launched.data);
        assert_eq!(launched.data["status"], "running");
        let task_id = launched.data["task_id"].as_str().unwrap().to_string();
        // Install the kill's test gate before the 100 ms timeout can expire:
        // the watchdog's timeout kill then pauses after publishing `killing`
        // and before it signals.
        let (reached, release) =
            aft_engine::test_bridge::bash_remote::bash_background::registry::install_kill_signal_gate_for_test(&task_id);
        reached
            .recv_timeout(std::time::Duration::from_secs(10))
            .expect("the timeout kill reached its signal step");

        let status_request: RawRequest = serde_json::from_value(json!({
            "id": "fg-timeout-status",
            "command": "bash_status",
            "session_id": "sandbox-spawn-test",
            "params": { "task_id": task_id },
        }))
        .unwrap();
        let status = std::thread::scope(|scope| {
            let (done_tx, done_rx) = std::sync::mpsc::channel();
            let ctx = &ctx;
            let status_request = &status_request;
            scope.spawn(move || {
                let _ = done_tx.send(crate::commands::bash_status::handle(status_request, ctx));
            });
            let answered_early = done_rx
                .recv_timeout(std::time::Duration::from_millis(300))
                .ok();
            release.send(()).expect("release the timeout kill");
            answered_early.unwrap_or_else(|| {
                done_rx
                    .recv_timeout(std::time::Duration::from_secs(10))
                    .expect("bash_status answered once the kill settled")
            })
        });

        assert!(status.success, "bash_status failed: {:?}", status.data);
        assert_eq!(
            status.data["status"], "timed_out",
            "status: {:?}",
            status.data
        );
        assert_eq!(status.data["exit_code"], 124, "status: {:?}", status.data);
        let exit_path = ctx
            .bash_background()
            .task_exit_path(&task_id, "sandbox-spawn-test")
            .expect("task exit path");
        assert_eq!(std::fs::read_to_string(exit_path).unwrap(), "killed");
    }

    /// The hard kill recorded for the task a `bash` request spawned.
    #[cfg(unix)]
    fn spawned_hard_kill_ms(extra: serde_json::Value) -> Option<u64> {
        let project = tempfile::tempdir().unwrap();
        let storage = tempfile::tempdir().unwrap();
        let ctx = spawn_test_context(project.path(), storage.path());
        let mut request = spawn_test_request("hard-kill", "sleep 30", false);
        for (key, value) in extra.as_object().unwrap() {
            // `worker_session` sits beside `session_id`, outside the bash arguments,
            // as the plugins send it.
            if key == crate::protocol::WORKER_SESSION_FIELD {
                request.params[key] = value.clone();
            } else {
                request.params["params"][key] = value.clone();
            }
        }
        let response = handle(&request, &ctx);
        assert!(response.success, "spawn failed: {:?}", response.data);
        let task_id = response.data["task_id"].as_str().unwrap().to_string();
        let json_path = ctx
            .bash_background()
            .task_json_path(&task_id, "sandbox-spawn-test")
            .expect("task json path");
        let task = crate::bash_background::persistence::read_task(&json_path).unwrap();
        stop_spawned_test_task(&ctx, &response);
        task.timeout_ms
    }

    // Nothing a delegated worker starts runs without a hard kill: a worker's
    // `wait: true` call without a timeout gets the same default as every other
    // call (it used to get none, and a stuck test run then held a worker for
    // fifteen hours). An explicit timeout always wins.
    #[cfg(unix)]
    #[test]
    fn worker_wait_without_timeout_gets_the_default_hard_kill() {
        let default_ms = crate::bash_background::registry::DEFAULT_BG_TIMEOUT.as_millis() as u64;
        assert_eq!(
            spawned_hard_kill_ms(json!({ "wait": true, "worker_session": true })),
            Some(default_ms)
        );
        assert_eq!(
            spawned_hard_kill_ms(json!({ "wait": true })),
            Some(default_ms)
        );
        assert_eq!(
            spawned_hard_kill_ms(json!({ "worker_session": true })),
            Some(default_ms)
        );
        assert_eq!(
            spawned_hard_kill_ms(json!({ "background": true, "worker_session": true })),
            Some(default_ms)
        );
        assert_eq!(
            spawned_hard_kill_ms(
                json!({ "wait": true, "worker_session": true, "timeout": 45_000 })
            ),
            Some(45_000)
        );
    }

    #[cfg(unix)]
    fn spawn_background_task(ctx: &AppContext, extra: serde_json::Value) -> String {
        let mut request = spawn_test_request("renew", "sleep 30", true);
        for (key, value) in extra.as_object().unwrap() {
            request.params["params"][key] = value.clone();
        }
        let response = handle(&request, ctx);
        assert!(response.success, "spawn failed: {:?}", response.data);
        response.data["task_id"].as_str().unwrap().to_string()
    }

    #[cfg(unix)]
    fn bash_output_for_test(
        ctx: &AppContext,
        project_root: &Path,
        request: &RawRequest,
        worker_preset: bool,
    ) -> String {
        let response =
            crate::bash_background::with_worker_preset(worker_preset, || handle(request, ctx));
        assert!(response.success, "bash spawn failed: {:?}", response.data);
        let task_id = response.data["task_id"].as_str().unwrap();
        let storage = crate::bash_background::task_storage_dir(ctx);
        let started = std::time::Instant::now();
        loop {
            let snapshot = ctx
                .bash_background()
                .status(
                    task_id,
                    "sandbox-spawn-test",
                    Some(project_root),
                    Some(&storage),
                    4096,
                )
                .expect("spawned task should be visible");
            if snapshot.info.status.is_terminal() {
                return snapshot.output_preview;
            }
            assert!(
                started.elapsed() < std::time::Duration::from_secs(10),
                "bash test task did not finish: {snapshot:?}"
            );
            std::thread::sleep(std::time::Duration::from_millis(25));
        }
    }

    #[cfg(unix)]
    fn worker_thread_output_request(id: &str) -> RawRequest {
        spawn_test_request(
            id,
            r#"printf '%s|%s' "${NEXTEST_TEST_THREADS-unset}" "${RUST_TEST_THREADS-unset}""#,
            true,
        )
    }

    #[cfg(unix)]
    fn without_test_thread_environment() -> impl Drop {
        struct Restore {
            values: [(&'static str, Option<std::ffi::OsString>); 2],
            _lock: crate::test_env::ProcessEnvLockGuard,
        }
        impl Drop for Restore {
            fn drop(&mut self) {
                for (name, value) in &self.values {
                    if let Some(value) = value {
                        std::env::set_var(name, value);
                    } else {
                        std::env::remove_var(name);
                    }
                }
            }
        }
        let lock = crate::test_env::process_env_lock();
        let values = ["NEXTEST_TEST_THREADS", "RUST_TEST_THREADS"].map(|name| {
            let previous = std::env::var_os(name);
            std::env::remove_var(name);
            (name, previous)
        });
        Restore {
            values,
            _lock: lock,
        }
    }

    #[cfg(unix)]
    #[test]
    fn worker_preset_bash_reads_valid_budget_and_skips_missing_or_garbage() {
        // The budget applies only when the child inherits no caller-selected value.
        // Nextest itself sets NEXTEST_TEST_THREADS in the fixture's environment.
        let _environment = without_test_thread_environment();
        let container = tempfile::tempdir().unwrap();
        let project = container.path().join("worktree");
        std::fs::create_dir(&project).unwrap();
        let storage = tempfile::tempdir().unwrap();
        let ctx = spawn_test_context(&project, storage.path());
        let budget_path = container.path().join(".cargo/alfonso-test-threads");

        std::fs::create_dir_all(budget_path.parent().unwrap()).unwrap();
        std::fs::write(&budget_path, "7\n").unwrap();
        let mut budget_request = worker_thread_output_request("budget-file");
        budget_request.params["params"]["workdir"] = json!(project.join("nested"));
        std::fs::create_dir(project.join("nested")).unwrap();
        assert_eq!(
            bash_output_for_test(&ctx, &project, &budget_request, true),
            "7|7"
        );

        std::fs::remove_file(&budget_path).unwrap();
        assert_eq!(
            bash_output_for_test(
                &ctx,
                &project,
                &worker_thread_output_request("budget-missing"),
                true
            ),
            "unset|unset"
        );

        std::fs::write(&budget_path, "garbage\n").unwrap();
        assert_eq!(
            bash_output_for_test(
                &ctx,
                &project,
                &worker_thread_output_request("budget-invalid"),
                true
            ),
            "unset|unset"
        );
    }

    #[cfg(unix)]
    #[test]
    fn worker_bash_respects_call_environment_and_head_or_plugin_worker_gets_no_default() {
        let _environment = without_test_thread_environment();
        let container = tempfile::tempdir().unwrap();
        let project = container.path().join("worktree");
        std::fs::create_dir(&project).unwrap();
        let budget_path = container.path().join(".cargo/alfonso-test-threads");
        std::fs::create_dir_all(budget_path.parent().unwrap()).unwrap();
        std::fs::write(&budget_path, "8\n").unwrap();
        let storage = tempfile::tempdir().unwrap();
        let ctx = spawn_test_context(&project, storage.path());

        // A per-call test-thread value cannot defeat the budget: the names are
        // refused before the launch, so the worker still gets its budget.
        let mut explicit = worker_thread_output_request("budget-explicit");
        explicit.params["params"]["env"] = json!({
            "NEXTEST_TEST_THREADS": "13",
            "RUST_TEST_THREADS": "17"
        });
        let refused = crate::bash_background::with_worker_preset(true, || handle(&explicit, &ctx));
        assert!(!refused.success, "{:?}", refused.data);
        assert_eq!(refused.data["code"], "blocked_env_var");
        assert_eq!(
            bash_output_for_test(
                &ctx,
                &project,
                &worker_thread_output_request("budget"),
                true
            ),
            "8|8"
        );

        let mut head = worker_thread_output_request("budget-head");
        head.params[crate::protocol::WORKER_SESSION_FIELD] = json!(true);
        assert_eq!(
            bash_output_for_test(&ctx, &project, &head, false),
            "unset|unset"
        );

        std::env::set_var("NEXTEST_TEST_THREADS", "19");
        std::env::set_var("RUST_TEST_THREADS", "23");
        assert_eq!(
            bash_output_for_test(
                &ctx,
                &project,
                &worker_thread_output_request("budget-inherited"),
                true
            ),
            "19|23"
        );
        assert_eq!(bash_output_for_test(&ctx, &project, &head, false), "19|23");
    }

    #[cfg(unix)]
    fn status_request(task_id: &str, worker: bool) -> RawRequest {
        let mut request = json!({
            "id": "renew-status",
            "command": "bash_status",
            "session_id": "sandbox-spawn-test",
            "params": { "task_id": task_id },
        });
        if worker {
            request[crate::protocol::WORKER_SESSION_FIELD] = json!(true);
        }
        serde_json::from_value(request).unwrap()
    }

    /// A delegated worker's status read (what its `bash_watch` polls) pushes
    /// the task's default hard kill to at least one worker wait limit away. A
    /// primary's read does not, and an explicit timeout is never extended.
    #[cfg(unix)]
    #[test]
    fn a_worker_status_read_extends_only_the_default_hard_kill() {
        let project = tempfile::tempdir().unwrap();
        let storage = tempfile::tempdir().unwrap();
        let ctx = spawn_test_context(project.path(), storage.path());
        ctx.update_config(|config| config.bash.worker_wait_max_ms = 50 * 60 * 1000);
        let registry = ctx.bash_background();
        let session = "sandbox-spawn-test";
        let default_ms = crate::bash_background::registry::DEFAULT_BG_TIMEOUT.as_millis() as u64;

        let implicit = spawn_background_task(&ctx, json!({}));
        let explicit = spawn_background_task(&ctx, json!({ "timeout": 45_000 }));

        crate::commands::bash_status::handle(&status_request(&implicit, false), &ctx);
        assert_eq!(
            registry.hard_kill_limit_ms_for_test(&implicit, session),
            Some(default_ms),
            "a primary's status read must not extend the kill"
        );

        crate::commands::bash_status::handle(&status_request(&implicit, true), &ctx);
        let renewed = registry
            .hard_kill_limit_ms_for_test(&implicit, session)
            .unwrap();
        assert!(
            renewed >= 50 * 60 * 1000,
            "a worker's status read extends the kill to the worker wait limit: {renewed}"
        );

        crate::commands::bash_status::handle(&status_request(&explicit, true), &ctx);
        assert_eq!(
            registry.hard_kill_limit_ms_for_test(&explicit, session),
            Some(45_000),
            "an explicit timeout is never extended"
        );

        for task_id in [&implicit, &explicit] {
            let _ = registry.kill(task_id, session);
        }
    }

    /// The watchdog kills by the extended limit: a task whose kill is due in
    /// 300 ms survives once a worker's wait extends it, while an identical
    /// task nobody waits on is timed out.
    #[cfg(unix)]
    #[test]
    fn an_extended_hard_kill_keeps_a_watched_task_alive() {
        let project = tempfile::tempdir().unwrap();
        let storage = tempfile::tempdir().unwrap();
        let ctx = spawn_test_context(project.path(), storage.path());
        let registry = ctx.bash_background();
        let session = "sandbox-spawn-test";

        let watched = spawn_background_task(&ctx, json!({}));
        let unwatched = spawn_background_task(&ctx, json!({}));
        registry.set_hard_kill_limit_ms_for_test(&watched, session, 300);
        registry.set_hard_kill_limit_ms_for_test(&unwatched, session, 300);
        assert!(registry
            .renew_hard_kill(&watched, session, std::time::Duration::from_secs(60))
            .is_some());

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        let status = |task_id: &str| {
            crate::commands::bash_status::handle(&status_request(task_id, false), &ctx).data
                ["status"]
                .as_str()
                .unwrap_or_default()
                .to_string()
        };
        while status(&unwatched) != "timed_out" {
            assert!(
                std::time::Instant::now() < deadline,
                "the unwatched task was never timed out"
            );
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        assert_eq!(status(&watched), "running");
        // The kill is named by the limit that fired, AFT's default, so it is
        // not mistaken for the command failing; a still-running task's status
        // names its own deadline.
        let killed = crate::commands::bash_status::handle(&status_request(&unwatched, true), &ctx);
        let reason = killed.data["status_reason"].as_str().unwrap_or_default();
        assert!(
            reason.starts_with("killed by AFT's default background limit of 0.3s (exit 124)"),
            "{:?}",
            killed.data
        );
        assert_eq!(killed.data["exit_code"], 124, "{:?}", killed.data);
        let alive = crate::commands::bash_status::handle(&status_request(&watched, false), &ctx);
        assert_eq!(
            alive.data["hard_kill"]["source"], "default",
            "{:?}",
            alive.data
        );
        assert!(alive.data["hard_kill"]["limit_ms"].as_u64().unwrap() >= 60_000);
        assert!(
            alive.data["elapsed_ms"].as_u64().is_some(),
            "{:?}",
            alive.data
        );
        let _ = registry.kill(&watched, session);
    }

    #[cfg(unix)]
    fn read_record(
        ctx: &AppContext,
        task_id: &str,
    ) -> crate::bash_background::persistence::PersistedTask {
        let path = ctx
            .bash_background()
            .task_json_path(task_id, "sandbox-spawn-test")
            .expect("task json path");
        crate::bash_background::persistence::read_task(&path).unwrap()
    }

    /// Rewrites the hard-kill limit in a task's record to `limit_ms`, as if
    /// the task had already run past its recorded limit while AFT was down
    /// (the start time cannot be faked: replay checks it against the live
    /// process).
    #[cfg(unix)]
    fn set_recorded_limit(ctx: &AppContext, task_id: &str, limit_ms: u64) {
        let path = ctx
            .bash_background()
            .task_json_path(task_id, "sandbox-spawn-test")
            .expect("task json path");
        let mut record = crate::bash_background::persistence::read_task(&path).unwrap();
        record.timeout_ms = Some(limit_ms);
        crate::bash_background::persistence::write_task(&path, &record).unwrap();
    }

    /// Simulates an AFT restart: the old engine lets go of its tasks without
    /// killing them (as an exiting AFT process does), and a fresh engine
    /// context over the same storage reloads the session's tasks from their
    /// records. `window_ms` is the worker wait limit the restarted engine
    /// grants. The old context must be detached first: a real restart never
    /// leaves the old registry running, and one that still held the child
    /// would see its own child die when the new engine kills it and record
    /// `failed` over the same task record.
    #[cfg(unix)]
    fn restart(old: &AppContext, project: &Path, storage: &Path, window_ms: u64) -> AppContext {
        old.bash_background().detach();
        let restarted = spawn_test_context(project, storage);
        restarted
            .bash_background()
            .set_worker_wait_window(std::time::Duration::from_millis(window_ms));
        restarted
            .bash_background()
            .replay_session_for_project(
                &crate::bash_background::task_storage_dir(&restarted),
                "sandbox-spawn-test",
                project,
            )
            .expect("replay after restart");
        restarted
    }

    /// A default kill a worker's waits extended is written to the task's
    /// record (with its source), so a restart that reloads the task past its
    /// original default limit keeps it alive instead of killing it at once.
    /// The record starts out already past due (200 ms) and the restarted
    /// engine grants only a 300 ms window, so only the written renewal can
    /// keep the task running.
    #[cfg(unix)]
    #[test]
    fn a_renewed_task_survives_a_restart_from_its_record() {
        let project = tempfile::tempdir().unwrap();
        let storage = tempfile::tempdir().unwrap();
        let ctx = spawn_test_context(project.path(), storage.path());
        let session = "sandbox-spawn-test";
        let task = spawn_background_task(&ctx, json!({}));
        set_recorded_limit(&ctx, &task, 200);
        let renewed = ctx
            .bash_background()
            .renew_hard_kill(&task, session, std::time::Duration::from_secs(2 * 3600))
            .expect("a default kill is renewable");

        let record = read_record(&ctx, &task);
        assert!(record.default_hard_kill, "the record carries the source");
        assert_eq!(
            record.timeout_ms,
            Some(renewed),
            "the renewed limit reached the record"
        );

        let restarted = restart(&ctx, project.path(), storage.path(), 300);
        std::thread::sleep(std::time::Duration::from_millis(1_500));
        let status =
            crate::commands::bash_status::handle(&status_request(&task, false), &restarted).data;
        assert_eq!(status["status"], "running", "{status:?}");
        let _ = restarted.bash_background().kill(&task, session);
    }

    /// A reloaded task whose recorded default limit passed during the
    /// downtime is granted one worker wait window from the restart (not
    /// killed the instant AFT comes back), stays renewable, and is still
    /// killed by the default limit once the waits stop.
    #[cfg(unix)]
    #[test]
    fn a_reloaded_default_kill_task_gets_one_window_then_is_killed() {
        let project = tempfile::tempdir().unwrap();
        let storage = tempfile::tempdir().unwrap();
        let ctx = spawn_test_context(project.path(), storage.path());
        let session = "sandbox-spawn-test";
        let task = spawn_background_task(&ctx, json!({}));
        assert!(read_record(&ctx, &task).default_hard_kill);
        // The recorded default limit passed while AFT was down.
        set_recorded_limit(&ctx, &task, 1);

        let reloaded_at = std::time::Instant::now();
        let restarted = restart(&ctx, project.path(), storage.path(), 3_000);
        let status = |restarted: &AppContext| {
            crate::commands::bash_status::handle(&status_request(&task, false), restarted).data
        };
        // Past at least two watchdog passes (one every 500 ms), which would
        // have killed a task whose limit was not extended.
        std::thread::sleep(std::time::Duration::from_millis(1_200));
        let early = status(&restarted);
        assert_eq!(
            early["status"], "running",
            "not killed when AFT comes back: {early:?}"
        );
        assert!(
            restarted
                .bash_background()
                .renew_hard_kill(&task, session, std::time::Duration::from_millis(3_000))
                .is_some(),
            "a reloaded default kill stays renewable"
        );
        let deadline = reloaded_at + std::time::Duration::from_secs(20);
        let killed = loop {
            let data = status(&restarted);
            if data["status"] == "timed_out" {
                break data;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "never killed once the waits stopped: {data:?}"
            );
            std::thread::sleep(std::time::Duration::from_millis(50));
        };
        assert!(
            reloaded_at.elapsed() >= std::time::Duration::from_millis(4_000),
            "killed before the renewed window ran out"
        );
        assert!(
            killed["status_reason"]
                .as_str()
                .unwrap_or_default()
                .starts_with("killed by AFT's default background limit"),
            "{killed:?}"
        );
        let _ = restarted.bash_background().kill(&task, session);
    }

    /// A caller's explicit `timeout` is never extended, after a restart
    /// either: a task reloaded past its timeout is killed, by that timeout.
    #[cfg(unix)]
    #[test]
    fn an_explicit_timeout_task_reloaded_past_its_timeout_is_killed() {
        let project = tempfile::tempdir().unwrap();
        let storage = tempfile::tempdir().unwrap();
        let ctx = spawn_test_context(project.path(), storage.path());
        let session = "sandbox-spawn-test";
        let task = spawn_background_task(&ctx, json!({ "timeout": 60_000 }));
        assert!(!read_record(&ctx, &task).default_hard_kill);
        // The caller's timeout passed while AFT was down.
        set_recorded_limit(&ctx, &task, 200);

        let restarted = restart(&ctx, project.path(), storage.path(), 2 * 3600 * 1000);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        loop {
            let data =
                crate::commands::bash_status::handle(&status_request(&task, false), &restarted)
                    .data;
            if data["status"] == "timed_out" {
                assert_eq!(
                    data["status_reason"], "killed by the `timeout` of 0.2s you passed (exit 124)",
                    "{data:?}"
                );
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "an explicit timeout was extended across the restart: {data:?}"
            );
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        let _ = restarted.bash_background().kill(&task, session);
    }

    /// A kill by the caller's own `timeout` is named as that, not as AFT's
    /// default limit.
    #[cfg(unix)]
    #[test]
    fn an_explicit_timeout_kill_is_named_as_the_callers_timeout() {
        let project = tempfile::tempdir().unwrap();
        let storage = tempfile::tempdir().unwrap();
        let ctx = spawn_test_context(project.path(), storage.path());
        let task = spawn_background_task(&ctx, json!({ "timeout": 200 }));
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        loop {
            let data =
                crate::commands::bash_status::handle(&status_request(&task, false), &ctx).data;
            if data["status"] == "timed_out" {
                assert_eq!(
                    data["status_reason"], "killed by the `timeout` of 0.2s you passed (exit 124)",
                    "{data:?}"
                );
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "never timed out: {data:?}"
            );
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
    }

    #[cfg(unix)]
    fn assert_worker_outside_rm_asks(
        mode: crate::config::SandboxMode,
        principal: crate::sandbox_spawn::AuthenticatedPrincipal,
    ) {
        use crate::sandbox_spawn::{with_worker_jail, SpawnPlan};
        use aft_engine::test_bridge::bash_remote::with_spawn_plan_for_test;

        let project = tempfile::tempdir().unwrap();
        let storage = tempfile::tempdir().unwrap();
        // Keep the target outside both the project and the temporary-directory
        // exemption used by the permission scanner.
        let outside = tempfile::tempdir_in(std::env::current_dir().unwrap()).unwrap();
        let target = outside.path().join("unapproved-delete");
        std::fs::write(&target, "keep me").unwrap();
        let ctx = spawn_test_context(project.path(), storage.path());
        ctx.update_config(|config| config.sandbox.profile.worker = mode);
        for requested_by_plugin in [false, true] {
            ctx.update_config(|config| config.bash_permissions = !requested_by_plugin);
            let mut request = spawn_test_request(
                "outside-rm",
                &format!("rm -- '{}'", target.display()),
                false,
            );
            request.params[crate::protocol::WORKER_SESSION_FIELD] = json!(true);
            request.params["params"]["permissions_requested"] = json!(requested_by_plugin);
            // Refuse at the spawn seam if approval is bypassed, so a failing
            // regression cannot actually delete the fixture.
            let run = |request: &RawRequest| {
                crate::sandbox_spawn::with_authenticated_principal(principal.clone(), || {
                    with_worker_jail(true, || {
                        with_spawn_plan_for_test(
                            SpawnPlan::refused_for_test("unapproved_spawn"),
                            || handle(request, &ctx),
                        )
                    })
                })
            };
            let response = run(&request);
            assert_eq!(
                response.data["code"], ERROR_PERMISSION_REQUIRED,
                "{response:?}"
            );
            assert!(!response.success);
            assert!(
                response.data["asks"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|ask| { ask["kind"] == "external_directory" }),
                "outside-project rm must ask: {response:?}"
            );
            assert_eq!(
                ctx.bash_background().try_health_counts().unwrap().running,
                0
            );
            assert_eq!(std::fs::read_to_string(&target).unwrap(), "keep me");

            let grants: Vec<_> = response.data["asks"]
                .as_array()
                .unwrap()
                .iter()
                .flat_map(|ask| ask["patterns"].as_array().unwrap())
                .cloned()
                .collect();
            request.params["params"]["permissions_granted"] = json!(grants);
            assert_eq!(
                run(&request).data["code"],
                "unapproved_spawn",
                "approval must allow the request to reach spawn policy"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn relaxed_worker_outside_rm_requires_approval() {
        assert_worker_outside_rm_asks(
            crate::config::SandboxMode::Standard,
            crate::sandbox_spawn::AuthenticatedPrincipal::FirstParty,
        );
    }

    #[cfg(unix)]
    #[test]
    fn off_worker_outside_rm_requires_approval() {
        assert_worker_outside_rm_asks(
            crate::config::SandboxMode::Off,
            crate::sandbox_spawn::AuthenticatedPrincipal::FirstParty,
        );
    }

    #[cfg(unix)]
    #[test]
    fn untrusted_worker_outside_rm_requires_approval() {
        assert_worker_outside_rm_asks(
            crate::config::SandboxMode::Standard,
            crate::sandbox_spawn::AuthenticatedPrincipal::RouteBind {
                trust: crate::sandbox_spawn::PrincipalTrust::Untrusted,
                route_channel: 9,
                route_epoch: 4,
                project_root: std::env::current_dir().unwrap(),
                harness: "mcp:test".to_string(),
                session_id: "sandbox-spawn-test".to_string(),
                principal_id: Some("unverified".to_string()),
            },
        );
    }

    #[cfg(unix)]
    fn worker_permission_test_plan(
        mode: crate::config::SandboxMode,
        project: &Path,
        storage: &Path,
    ) -> crate::sandbox_spawn::SpawnPlan {
        let mut profile = crate::sandbox_profile::SandboxProfile::build(
            vec![project.to_path_buf()],
            Vec::new(),
            Vec::new(),
            Vec::new(),
            Vec::new(),
            Vec::new(),
            Vec::new(),
            storage.to_path_buf(),
        )
        .unwrap();
        profile.mode = mode;
        // Never execute the requested rm even if the approval guard regresses.
        crate::sandbox_spawn::SpawnPlan::launcher_for_test(profile, PathBuf::from("/bin/false"))
    }

    #[cfg(unix)]
    #[test]
    fn strict_worker_uncontained_plan_requires_approval() {
        use crate::config::SandboxMode;
        use crate::sandbox_spawn::with_worker_jail;
        use aft_engine::test_bridge::bash_remote::with_spawn_plan_for_test;

        let project = tempfile::tempdir().unwrap();
        let storage = tempfile::tempdir().unwrap();
        let ctx = spawn_test_context(project.path(), storage.path());
        ctx.update_config(|config| {
            config.sandbox.profile.worker = SandboxMode::Strict;
            config.bash_permissions = true;
        });
        let request = spawn_test_request("strict-uncontained", "rm /outside-project/file", false);
        for mode in [SandboxMode::Off, SandboxMode::Standard] {
            let plan = worker_permission_test_plan(mode, project.path(), storage.path());
            let response = with_worker_jail(true, || {
                with_spawn_plan_for_test(plan, || handle(&request, &ctx))
            });
            assert_eq!(
                response.data["code"], ERROR_PERMISSION_REQUIRED,
                "{response:?}"
            );
            assert!(!response.data["asks"].as_array().unwrap().is_empty());
            assert_eq!(
                ctx.bash_background().try_health_counts().unwrap().running,
                0
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn strict_worker_contained_plan_keeps_scanner_report_only() {
        use crate::config::SandboxMode;
        use crate::sandbox_spawn::with_worker_jail;
        use aft_engine::test_bridge::bash_remote::with_spawn_plan_for_test;

        let project = tempfile::tempdir().unwrap();
        let storage = tempfile::tempdir().unwrap();
        let ctx = spawn_test_context(project.path(), storage.path());
        ctx.update_config(|config| {
            config.sandbox.profile.worker = SandboxMode::Strict;
            config.bash_permissions = true;
        });
        let request = spawn_test_request("strict-contained", "rm /outside-project/file", false);
        let plan = worker_permission_test_plan(SandboxMode::Strict, project.path(), storage.path());
        let response = with_worker_jail(true, || {
            with_spawn_plan_for_test(plan, || handle(&request, &ctx))
        });
        assert!(response.success, "{response:?}");
        let task = response.data["task_id"].as_str().unwrap();
        assert!(!read_record(&ctx, task).scanner_report.is_empty());
        stop_spawned_test_task(&ctx, &response);
    }

    #[cfg(unix)]
    mod optional_broker_tests {
        include!("bash_optional_broker_tests.rs");
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    mod host_lane_tests {
        include!("bash/host_lane_tests.rs");
    }

    #[cfg(unix)]
    #[test]
    fn sandbox_escape_binds_the_exact_command_and_refuses_untrusted_requests() {
        let project = tempfile::tempdir().unwrap();
        let storage = tempfile::tempdir().unwrap();
        let ctx = spawn_test_context(project.path(), storage.path());
        ctx.update_config(|config| {
            config.sandbox.profile.head = crate::config::SandboxMode::Strict
        });
        crate::sandbox_spawn::install_sandbox_spawn_test_seam(project.path().to_path_buf());
        let mut request = spawn_test_request("host-ask", "printf 'exact  value'", false);
        request.params["params"]["escape_sandbox"] = json!("Check the fixture.");

        let response = handle(&request, &ctx);
        assert!(!response.success);
        assert_eq!(
            response
                .data
                .get("code")
                .and_then(serde_json::Value::as_str),
            Some(crate::sandbox_spawn::sandbox_escape::REQUIRED_CODE)
        );
        let ask = &response.data["sandbox_escape"];
        assert_eq!(ask["command"], "printf 'exact  value'");
        let canonical_project = project.path().canonicalize().unwrap();
        assert_eq!(ask["cwd"].as_str(), canonical_project.to_str());
        let grant_id = ask["grant_id"].as_str().unwrap().to_string();
        assert!(grant_id.starts_with("esc_"));

        let mut changed = spawn_test_request("host-changed", "printf 'exact  valuE'", false);
        changed.params["params"]["escape_sandbox"] = json!("Check the fixture.");
        changed.params["params"]["permissions_granted"] = json!([grant_id]);
        let changed_response = handle(&changed, &ctx);
        assert!(!changed_response.success);
        assert_eq!(changed_response.data["code"], "sandbox_escalation_denied");
        assert_eq!(changed_response.data["mismatch_class"], "digest_mismatch");
        assert_eq!(
            ctx.bash_background().try_health_counts().unwrap().running,
            0
        );

        let mut approved = spawn_test_request("host-approved", "printf 'exact  value'", false);
        approved.params["params"]["escape_sandbox"] = json!("Check the fixture.");
        approved.params["params"]["permissions_granted"] = json!([grant_id]);
        let invalidated_response = handle(&approved, &ctx);
        assert!(!invalidated_response.success);
        assert_eq!(invalidated_response.data["mismatch_class"], "consumed");

        approved.params["params"]
            .as_object_mut()
            .unwrap()
            .remove("permissions_granted");
        let remint_response = handle(&approved, &ctx);
        assert!(!remint_response.success);
        assert_eq!(
            remint_response.data["code"],
            crate::sandbox_spawn::sandbox_escape::REQUIRED_CODE
        );
        let fresh_grant = remint_response.data["sandbox_escape"]["grant_id"]
            .as_str()
            .unwrap()
            .to_string();
        approved.params["params"]["permissions_granted"] = json!([fresh_grant]);
        let approved_response = handle(&approved, &ctx);
        assert!(approved_response.success, "{:#?}", approved_response.data);
        assert_eq!(
            crate::sandbox_spawn::sandbox_spawn_test_observations(project.path())
                .last()
                .map(|observation| observation.requested_tier),
            Some(crate::sandbox_spawn::RequestedSandboxTier::Host)
        );
        stop_spawned_test_task(&ctx, &approved_response);

        let consumed_response = handle(&approved, &ctx);
        assert!(!consumed_response.success);
        assert_eq!(consumed_response.data["mismatch_class"], "consumed");

        let principal = crate::sandbox_spawn::AuthenticatedPrincipal::RouteBind {
            trust: crate::sandbox_spawn::PrincipalTrust::Untrusted,
            route_channel: 4,
            route_epoch: 2,
            project_root: project.path().to_path_buf(),
            harness: "mcp:test".to_string(),
            session_id: "mcp-session".to_string(),
            principal_id: Some("unverified".to_string()),
        };
        let denied = crate::sandbox_spawn::with_authenticated_principal(principal, || {
            handle(&request, &ctx)
        });
        assert!(!denied.success);
        assert_eq!(denied.data["code"], "sandbox_escalation_denied");
        use aft_engine::test_bridge::bash_remote::EscalationGrantStoreTestExt as _;
        use aft_engine::test_bridge::display_data::AppContextTestExt as _;
        assert_eq!(ctx.escalation_grants().lock().len_for_test(), 2);
        crate::sandbox_spawn::clear_sandbox_spawn_test_seam(project.path());
    }

    #[test]
    #[cfg(unix)]
    fn sandbox_escape_handler_refuses_a_first_party_mcp_harness_before_minting() {
        use aft_engine::test_bridge::bash_remote::EscalationGrantStoreTestExt as _;
        use aft_engine::test_bridge::display_data::AppContextTestExt as _;

        let project = tempfile::tempdir().unwrap();
        let storage = tempfile::tempdir().unwrap();
        let ctx = spawn_test_context(project.path(), storage.path());
        ctx.update_config(|config| {
            config.sandbox.profile.head = crate::config::SandboxMode::Strict
        });
        let mut request = spawn_test_request("mcp-escape", "true", false);
        request.params["params"]["escape_sandbox"] = json!("Check the fixture.");
        let principal = crate::sandbox_spawn::AuthenticatedPrincipal::RouteBind {
            trust: crate::sandbox_spawn::PrincipalTrust::FirstParty,
            route_channel: 4,
            route_epoch: 2,
            project_root: project.path().to_path_buf(),
            harness: "mcp:test".into(),
            session_id: "mcp-session".into(),
            principal_id: Some("reserved:fixture".into()),
        };
        let response = crate::sandbox_spawn::with_authenticated_principal(principal, || {
            handle(&request, &ctx)
        });
        assert_eq!(response.data["code"], "sandbox_escalation_denied");
        assert!(response.data.get("sandbox_escape").is_none());
        assert_eq!(ctx.escalation_grants().lock().len_for_test(), 0);
    }

    #[test]
    fn foreground_and_background_bash_both_resolve_a_spawn_plan() {
        use crate::sandbox_spawn::{
            clear_sandbox_spawn_test_seam, install_sandbox_spawn_test_seam,
            sandbox_spawn_test_observations, AuthenticatedPrincipal, RequestedSandboxTier,
            SandboxTaskKind,
        };

        let project = tempfile::tempdir().unwrap();
        let storage = tempfile::tempdir().unwrap();
        let ctx = spawn_test_context(project.path(), storage.path());
        install_sandbox_spawn_test_seam(project.path().to_path_buf());

        let foreground = handle(
            &spawn_test_request("sandbox-foreground", "echo foreground", false),
            &ctx,
        );
        assert!(
            foreground.success,
            "foreground spawn failed: {foreground:?}"
        );
        let background = handle(
            &spawn_test_request("sandbox-background", "echo background", true),
            &ctx,
        );
        assert!(
            background.success,
            "background spawn failed: {background:?}"
        );

        let observations = sandbox_spawn_test_observations(project.path());
        clear_sandbox_spawn_test_seam(project.path());
        assert_eq!(observations.len(), 2);
        assert_eq!(
            observations
                .iter()
                .map(|observation| observation.task_kind)
                .collect::<Vec<_>>(),
            vec![
                SandboxTaskKind::BashForeground,
                SandboxTaskKind::BashBackground,
            ]
        );
        assert!(observations.iter().all(|observation| {
            observation.principal == AuthenticatedPrincipal::FirstParty
                && observation.requested_tier == RequestedSandboxTier::Disabled
        }));

        stop_spawned_test_task(&ctx, &foreground);
        stop_spawned_test_task(&ctx, &background);
    }

    #[test]
    fn refused_test_plan_fails_closed_before_process_creation() {
        use crate::sandbox_spawn::SpawnPlan;
        use aft_engine::test_bridge::bash_remote::with_spawn_plan_for_test;

        let project = tempfile::tempdir().unwrap();
        let storage = tempfile::tempdir().unwrap();
        let sentinel = project.path().join("must-not-exist");
        let ctx = spawn_test_context(project.path(), storage.path());
        let request = spawn_test_request(
            "sandbox-refused",
            &format!("touch {}", sentinel.display()),
            false,
        );

        let response = with_spawn_plan_for_test(
            SpawnPlan::refused_for_test("sandbox_principal_unknown"),
            || handle(&request, &ctx),
        );

        assert!(!response.success);
        assert_eq!(
            response
                .data
                .get("code")
                .and_then(serde_json::Value::as_str),
            Some("sandbox_principal_unknown")
        );
        assert!(!sentinel.exists());
    }

    #[cfg(windows)]
    #[test]
    fn unsupported_platform_refuses_before_rewrite_or_spawn() {
        use crate::sandbox_spawn::{
            clear_sandbox_spawn_test_seam, install_sandbox_spawn_test_seam,
            sandbox_spawn_test_observations, windows_mxc,
        };

        let project = tempfile::tempdir().unwrap();
        let storage = tempfile::tempdir().unwrap();
        let file = project.path().join("rewrite-probe.txt");
        std::fs::write(&file, "must-not-be-read").unwrap();
        let ctx = spawn_test_context(project.path(), storage.path());
        ctx.update_config(|config| {
            config.sandbox.profile.head = crate::config::SandboxMode::Strict;
            config.experimental_bash_rewrite = true;
        });
        install_sandbox_spawn_test_seam(project.path().to_path_buf());
        let request = spawn_test_request(
            "unsupported-sandbox-platform",
            &format!("cat {}", file.display()),
            false,
        );

        let response =
            windows_mxc::with_test_support(windows_mxc::Support::LauncherMissing, || {
                handle(&request, &ctx)
            });
        let observations = sandbox_spawn_test_observations(project.path());
        clear_sandbox_spawn_test_seam(project.path());

        assert!(!response.success);
        assert_eq!(response.data["code"], "sandbox_unavailable");
        assert_eq!(
            response.data["message"],
            "The Windows sandbox launcher (aft-mxc-launch.exe) is missing next to aft.exe. Sandboxing is off. Install AFT from a release package to use it."
        );
        assert!(observations.is_empty(), "no child spawn may be resolved");
    }

    #[cfg(unix)]
    #[test]
    fn launcher_test_plan_wraps_the_spawned_command_line() {
        use std::fs;
        use std::time::{Duration, Instant};

        use crate::sandbox_profile::SandboxProfile;
        use crate::sandbox_spawn::SpawnPlan;
        use aft_engine::test_bridge::bash_remote::with_spawn_plan_for_test;

        let project = tempfile::tempdir().unwrap();
        let storage = tempfile::tempdir().unwrap();
        let args_log = project.path().join("launcher-args.txt");
        let launcher_script = project.path().join("sandbox-launch");
        let launcher = PathBuf::from("/bin/sh");
        crate::executable_cache::write_executable_with_mode(
            &launcher_script,
            br#"printf '%s\n' "$0" "$@" > "$BASHENV_TEST_LAUNCH_ARGS.tmp"
mv -f "$BASHENV_TEST_LAUNCH_ARGS.tmp" "$BASHENV_TEST_LAUNCH_ARGS"
[ "$1" = "--profile-json" ] || exit 92
[ -n "$2" ] || exit 93
[ "$3" = "--failure-fd" ] || exit 95
[ "$5" = "--report-file" ] || exit 96
[ "$7" = "--" ] || exit 94
shift 7
exec "$@"
"#,
            0o700,
        )
        .unwrap();

        let profile = SandboxProfile::build(
            vec![project.path().to_path_buf()],
            Vec::new(),
            Vec::new(),
            Vec::new(),
            Vec::new(),
            Vec::new(),
            Vec::new(),
            storage.path().to_path_buf(),
        )
        .unwrap();
        let plan = SpawnPlan::launcher_for_test(profile, launcher.clone());
        let ctx = spawn_test_context(project.path(), storage.path());
        let request: RawRequest = serde_json::from_value(json!({
            "id": "sandbox-launcher",
            "command": "bash",
            "session_id": "sandbox-spawn-test",
            "params": {
                "command": "printf launcher-wrapped",
                "compressed": false,
                "env": { "BASHENV_TEST_LAUNCH_ARGS": args_log.to_string_lossy() },
            },
        }))
        .unwrap();

        let response = with_spawn_plan_for_test(plan, || handle(&request, &ctx));
        assert!(response.success, "launcher spawn failed: {response:?}");

        let started = Instant::now();
        while !args_log.exists() {
            assert!(
                started.elapsed() < Duration::from_secs(20),
                "fake launcher did not record its argv; response={response:?}; status={:?}",
                ctx.bash_background().status(
                    response.data["task_id"].as_str().unwrap(),
                    "sandbox-spawn-test",
                    None,
                    None,
                    4096,
                )
            );
            std::thread::sleep(Duration::from_millis(10));
        }
        let args = fs::read_to_string(&args_log).unwrap();
        let lines: Vec<&str> = args.lines().collect();
        assert_eq!(lines[0], "sandbox-launch");
        assert_eq!(lines[1], "--profile-json");
        assert!(serde_json::from_str::<serde_json::Value>(lines[2]).is_ok());
        assert_eq!(lines[3], "--failure-fd");
        assert_eq!(
            lines[4],
            aft_engine::test_bridge::bash_remote::CHILD_FAILURE_FD.to_string()
        );
        assert_eq!(lines[5], "--report-file");
        assert!(Path::new(lines[6]).starts_with(storage.path().canonicalize().unwrap()));
        assert_eq!(lines[7], "--");
        assert!(lines.len() >= 10, "wrapped argv missing target: {lines:?}");

        stop_spawned_test_task(&ctx, &response);
    }

    #[cfg(unix)]
    #[test]
    fn launcher_init_failure_is_terminal_without_unsandboxed_retry() {
        use std::fs;
        use std::time::{Duration, Instant};

        use crate::response_finalize::DispatchOutcome;
        use crate::sandbox_profile::SandboxProfile;
        use crate::sandbox_spawn::SpawnPlan;
        use aft_engine::test_bridge::bash_remote::with_spawn_plan_for_test;

        let project = tempfile::tempdir().unwrap();
        let storage = tempfile::tempdir().unwrap();
        let launcher_script = project.path().join("sandbox-launch");
        let launcher = PathBuf::from("/bin/sh");
        let launcher_spawns = project.path().join("launcher-spawns");
        let command_marker = project.path().join("command-must-not-run");
        crate::executable_cache::write_executable_with_mode(
            &launcher_script,
            format!(
                "printf 'spawn\\n' >> '{}'\necho 'sandbox_unavailable: test backend failed' >&2\nprintf %s sandbox_unavailable >&\"$4\"\nexit 78\n",
                launcher_spawns.display()
            )
            .as_bytes(),
            0o700,
        )
        .unwrap();

        let profile = SandboxProfile::build(
            vec![project.path().to_path_buf()],
            Vec::new(),
            Vec::new(),
            Vec::new(),
            Vec::new(),
            Vec::new(),
            Vec::new(),
            storage.path().to_path_buf(),
        )
        .unwrap();
        let plan = SpawnPlan::launcher_for_test(profile, launcher);
        let ctx = spawn_test_context(project.path(), storage.path());
        let mut request = spawn_test_request(
            "sandbox-unavailable",
            &format!("printf command-ran > '{}'", command_marker.display()),
            false,
        );
        request.params["params"]["foreground_orchestrate"] = json!(true);

        let spawn_response = with_spawn_plan_for_test(plan, || handle(&request, &ctx));
        assert!(
            spawn_response.success,
            "launcher spawn failed: {spawn_response:?}"
        );
        let task_id = spawn_response.data["task_id"].as_str().unwrap().to_string();
        let outcome =
            crate::commands::bash_orchestrate::build_bash_outcome(&request, &ctx, spawn_response);
        let terminal = match outcome {
            DispatchOutcome::Immediate(response) => response,
            DispatchOutcome::Deferred(mut pending) => {
                let started = Instant::now();
                loop {
                    if let Some(response) = (pending.poll)(&ctx) {
                        break response;
                    }
                    assert!(
                        started.elapsed() < Duration::from_secs(20),
                        "sandbox launcher failure did not terminate; status={:?}",
                        ctx.bash_background().status(
                            &task_id,
                            "sandbox-spawn-test",
                            None,
                            None,
                            4096,
                        )
                    );
                    std::thread::sleep(Duration::from_millis(10));
                }
            }
        };
        assert!(!terminal.success, "terminal response: {terminal:?}");
        assert_eq!(terminal.data["code"], "sandbox_unavailable");
        assert_eq!(
            terminal.data["exit_code"],
            crate::sandbox_spawn::SANDBOX_UNAVAILABLE_EXIT_CODE
        );

        std::thread::sleep(Duration::from_millis(650));
        let status_request: RawRequest = serde_json::from_value(json!({
            "id": "sandbox-unavailable-status",
            "command": "bash_status",
            "session_id": "sandbox-spawn-test",
            "params": { "task_id": task_id },
        }))
        .unwrap();
        let status = crate::commands::bash_status::handle(&status_request, &ctx);
        assert!(!status.success, "status response: {status:?}");
        assert_eq!(status.data["code"], "sandbox_unavailable");
        assert_eq!(
            status.data["exit_code"],
            crate::sandbox_spawn::SANDBOX_UNAVAILABLE_EXIT_CODE
        );
        assert_eq!(
            fs::read_to_string(&launcher_spawns)
                .unwrap()
                .lines()
                .count(),
            1,
            "sandbox launcher must be spawned exactly once"
        );
        assert!(
            !command_marker.exists(),
            "sandbox failure must never retry the command unsandboxed"
        );
    }

    #[cfg(unix)]
    #[test]
    fn permission_retry_reclassified_as_first_party_resolves_native_plan() {
        use crate::sandbox_spawn::{
            clear_sandbox_spawn_test_seam, install_sandbox_spawn_test_seam,
            sandbox_spawn_test_observations, with_authenticated_principal, AuthenticatedPrincipal,
            PrincipalTrust, RequestedSandboxTier,
        };

        let project = tempfile::tempdir().unwrap();
        let storage = tempfile::tempdir().unwrap();
        let ctx = spawn_test_context(project.path(), storage.path());
        ctx.update_config(|config| {
            config.sandbox.profile.head = crate::config::SandboxMode::Strict;
            config.bash_permissions = true;
        });
        install_sandbox_spawn_test_seam(project.path().to_path_buf());

        // Native first-party scans are report-only, so use an untrusted route
        // for the initial prompt and then exercise the adverse case where the
        // retry is reclassified as first-party under the same enabled policy.
        let mut request = spawn_test_request("permission-retry", "git status --short", false);
        request.params["params"]["permissions_requested"] = json!(true);
        let untrusted = AuthenticatedPrincipal::RouteBind {
            trust: PrincipalTrust::Untrusted,
            route_channel: 9,
            route_epoch: 4,
            project_root: project.path().to_path_buf(),
            harness: "mcp:test".to_string(),
            session_id: "sandbox-spawn-test".to_string(),
            principal_id: Some("unverified".to_string()),
        };
        let permission_required =
            with_authenticated_principal(untrusted, || handle(&request, &ctx));
        assert!(!permission_required.success);
        assert_eq!(permission_required.data["code"], ERROR_PERMISSION_REQUIRED);

        let mut grants = Vec::new();
        for ask in permission_required.data["asks"].as_array().unwrap() {
            let candidates = ask["always"]
                .as_array()
                .filter(|values| !values.is_empty())
                .or_else(|| ask["patterns"].as_array())
                .unwrap();
            grants.extend(
                candidates
                    .iter()
                    .filter_map(serde_json::Value::as_str)
                    .map(str::to_string),
            );
        }
        assert!(!grants.is_empty());
        assert!(grants.iter().all(|grant| !grant.starts_with("esc_")));
        request.params["params"]["permissions_granted"] = json!(grants);

        let retried = handle(&request, &ctx);
        assert!(retried.success, "permission retry failed: {retried:?}");
        let task_id = retried.data["task_id"].as_str().unwrap();
        let snapshot = ctx
            .bash_background()
            .status(
                task_id,
                "sandbox-spawn-test",
                Some(project.path()),
                Some(storage.path()),
                4096,
            )
            .expect("retried sandbox task status");
        assert!(
            snapshot.sandbox_native,
            "permission grants must not select an unsandboxed spawn plan"
        );

        let observations = sandbox_spawn_test_observations(project.path());
        clear_sandbox_spawn_test_seam(project.path());
        assert_eq!(observations.len(), 1);
        assert_eq!(observations[0].requested_tier, RequestedSandboxTier::Native);
        stop_spawned_test_task(&ctx, &retried);
    }
    #[cfg(unix)]
    #[path = "bash_env_tests.rs"]
    mod bash_env_tests;

    #[cfg(unix)]
    #[path = "bash_cd_tests.rs"]
    mod bash_cd_tests;

    #[cfg(unix)]
    #[path = "settings_watch_tests.rs"]
    mod settings_watch_tests;

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    #[path = "bash_unsafe_kill_tests.rs"]
    mod bash_unsafe_kill_tests;
}
