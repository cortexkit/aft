use super::*;

#[allow(clippy::too_many_arguments)]
pub(super) fn resolve_unix_sandbox(
    ctx: &dyn SandboxHost,
    principal: &AuthenticatedPrincipal,
    requested_tier: RequestedSandboxTier,
    task_kind: SandboxTaskKind,
    task_bundle_dir: &Path,
    host_escalation: Option<&HostEscalationAttempt>,
    mode: SandboxMode,
    requirement: Option<SandboxRequirement>,
) -> SpawnPlan {
    if let Some(plan) = platform_sandbox_plan(mode, requested_tier, cfg!(unix)) {
        return plan;
    }
    if requested_tier == RequestedSandboxTier::Host && principal_requires_strict(principal) {
        return SpawnPlan::Refused {
            code: "sandbox_escalation_denied",
            message: "sandbox host escalation is unavailable to untrusted principals".to_string(),
            mismatch_class: Some("wrong_principal"),
        };
    }

    if mode != SandboxMode::Off && (worker_jail_active() || !principal_is_first_party(principal)) {
        // A jailed worker never runs unconfined: neither an unsandboxed tier
        // nor a host escalation, nor a principal the native launcher refuses.
        if requested_tier != RequestedSandboxTier::Native {
            return worker_jail_refusal("the command asked to leave the sandbox");
        }
        if !cfg!(unix) {
            return worker_jail_refusal("the route's principal cannot use the native launcher");
        }
    }

    // An off-profile worker still uses the launcher for its private temp and
    // credential-stripped environment; the launcher installs no OS policy.
    if mode == SandboxMode::Off && (!cfg!(unix) || !worker_jail_active()) {
        return SpawnPlan::Unsandboxed;
    }
    if requested_tier == RequestedSandboxTier::Disabled && mode != SandboxMode::Off {
        return worker_jail_refusal("the command asked to disable the configured sandbox profile");
    }

    if requested_tier == RequestedSandboxTier::Host {
        if !principal_is_first_party(principal) {
            return SpawnPlan::Refused {
                code: "sandbox_escalation_denied",
                message: "sandbox host escalation is unavailable to untrusted principals"
                    .to_string(),
                mismatch_class: Some("wrong_principal"),
            };
        }

        #[cfg(unix)]
        {
            let Some(attempt) = host_escalation else {
                return escalation_refused(EscalationRefusal::DigestMismatch);
            };
            return match consume_host_escalation_grant_at(ctx, principal, attempt, Instant::now()) {
                Ok(prepared) => SpawnPlan::Host {
                    shell_path: attempt.shell_path.clone(),
                    environment: prepared.environment().clone(),
                }
                .with_prepared_task(prepared),
                Err(refusal) => escalation_refused(refusal),
            };
        }

        #[cfg(all(not(unix), not(windows)))]
        {
            let _ = (ctx, task_kind, task_bundle_dir, host_escalation);
            unreachable!("unsupported platforms return before host-tier resolution");
        }
    }

    #[cfg(unix)]
    {
        let setup_refusal = |cause: String| {
            requirement.map_or_else(
                || sandbox_setup_refusal(ctx, principal, &cause),
                |requirement| {
                    requirement
                        .refused(format!("the strict sandbox could not be prepared: {cause}"))
                },
            )
        };
        let resolved = crate::pinned_executable::with_task_image(task_bundle_dir, || {
            let profile = match build_native_profile(ctx, principal, task_bundle_dir, mode) {
                Ok(profile) => profile,
                Err(error) => {
                    return setup_refusal(error);
                }
            };
            let launcher_path = match native_launcher_path(ctx) {
                Ok(path) => path,
                Err(error) => {
                    let _ = cleanup_task_temp_dir(&profile.temp_dir);
                    return setup_refusal(format!("failed to locate the aft executable: {error}"));
                }
            };
            crate::slog_info!(
            "sandbox profile apply: tier=native task_kind={task_kind:?} writable_roots={} read_deny={}",
            profile.writable_roots.len(),
            profile.read_deny.len()
        );
            crate::slog_debug!(
            "sandbox profile paths: tier=native writable_roots={:?} write_deny_nested={:?} read_deny={:?} socket_deny={:?} cache_roots={:?} temp_dir={:?}",
            profile.writable_roots,
            profile.write_deny_nested,
            profile.read_deny,
            profile.socket_deny,
            profile.cache_roots,
            profile.temp_dir
        );
            SpawnPlan::Launcher {
                profile,
                launcher_path,
                task_launcher: cfg!(target_os = "linux")
                    .then(|| crate::pinned_executable::task_executable(task_bundle_dir)),
            }
        });
        match resolved {
            Ok(plan) => plan,
            Err(error) => setup_refusal(format!(
                "failed to retain the startup executable for the task: {error}"
            )),
        }
    }

    #[cfg(all(not(unix), not(windows)))]
    {
        let _ = (ctx, principal, task_kind, task_bundle_dir);
        unreachable!("unsupported platforms return before native-tier resolution")
    }
}
