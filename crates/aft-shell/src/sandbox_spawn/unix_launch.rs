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
        // A worker can leave the sandbox only with a one-shot escape card grant.
        // The host tier still verifies that grant before returning a spawn plan.
        let escape_attempt =
            requested_tier == RequestedSandboxTier::Host && host_escalation.is_some();
        if requested_tier != RequestedSandboxTier::Native && !escape_attempt {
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
        native_launch::resolve_native_launch(
            ctx,
            principal,
            task_bundle_dir,
            task_kind,
            mode,
            setup_refusal,
        )
    }

    #[cfg(all(not(unix), not(windows)))]
    {
        let _ = (ctx, principal, task_kind, task_bundle_dir);
        unreachable!("unsupported platforms return before native-tier resolution")
    }
}
