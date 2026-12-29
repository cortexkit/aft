use super::*;
use crate::bash_background::BashShell;
use crate::windows_shell::WindowsShell;

/// The interpreter selected for the approval, not a program name to search
/// for again in the (possibly request-controlled) child PATH.
#[derive(Debug, Clone)]
pub struct PinnedShell {
    pub path: PathBuf,
    selector: BashShell,
    kind: launch::ShellKind,
}

pub fn resolve_shell(selector: BashShell) -> Option<PinnedShell> {
    let shell = if selector.is_powershell() {
        WindowsShell::Pwsh
    } else {
        super::super::windows_mxc::host_shell_candidate()?
    };
    let executable = match &shell {
        WindowsShell::Posix(path) => path.clone(),
        _ => crate::effective_path::which_installed(shell.binary().as_ref()).ok()?,
    };
    let path = crate::windows_path::normalize_windows_path(&executable.canonicalize().ok()?);
    let kind = match shell {
        WindowsShell::Posix(_) => launch::ShellKind::Posix,
        WindowsShell::Cmd => launch::ShellKind::Cmd,
        WindowsShell::Pwsh | WindowsShell::Powershell => launch::ShellKind::PowerShell,
    };
    Some(PinnedShell {
        path,
        selector,
        kind,
    })
}

pub fn pinned_shell(ctx: &dyn SandboxHost, grant_id: &str, selector: BashShell) -> Option<PathBuf> {
    let store = ctx.escalation_grants().inner_lock();
    let grant = store.grants.get(grant_id)?;
    (grant.shell.selector == selector).then(|| grant.shell.path.clone())
}

pub fn prepare_environment(
    ctx: &dyn SandboxHost,
    overrides: &HashMap<String, String>,
    child_storage: &Path,
) -> Result<ChildEnvironment, String> {
    // Win32 treats env names case-insensitively. Apply AFT's shims and stripping
    // to the same spelling that will win when the child environment is built.
    let mut overrides = overrides.iter().collect::<Vec<_>>();
    overrides.sort_unstable_by_key(|(name, _)| *name);
    let mut overrides: HashMap<_, _> = overrides
        .into_iter()
        .rev()
        .map(|(name, value)| (name.to_ascii_uppercase(), value.clone()))
        .collect();
    crate::agent_child_env::inject(ctx.config().as_ref(), child_storage, &mut overrides, None)?;
    crate::agent_child_env::managed_chat::apply_local(&mut overrides);
    let environment = sandboxed_child_environment(&overrides, &std::env::temp_dir());
    // Prefer uppercase overrides to an inherited mixed-case spelling.
    Ok(environment
        .into_iter()
        .rev()
        .map(|(name, value)| (name.to_ascii_uppercase(), value))
        .collect())
}

pub fn mint(
    ctx: &dyn SandboxHost,
    principal: &AuthenticatedPrincipal,
    invocation: &HostEscalationAttempt,
    shell: PinnedShell,
) -> Result<String, String> {
    let mut store = ctx.escalation_grants().inner_lock();
    let id = store.mint_id()?;
    store.grants.insert(
        id.clone(),
        EscalationGrant {
            principal: principal.clone(),
            root: invocation.root.clone(),
            digest: invocation_digest(invocation),
            expires_at: Instant::now() + ESCALATION_GRANT_TTL,
            consumed: false,
            escape_card: sandbox_escape::EscapeCardApproval::at_mint(),
            shell,
        },
    );
    Ok(id)
}

pub(in crate::sandbox_spawn) fn resolve(
    ctx: &dyn SandboxHost,
    principal: &AuthenticatedPrincipal,
    task_kind: SandboxTaskKind,
    attempt: Option<&HostEscalationAttempt>,
) -> SpawnPlan {
    if principal_requires_strict(principal) {
        return SpawnPlan::Refused {
            code: "sandbox_escalation_denied",
            message: "sandbox host escalation is unavailable to untrusted principals".to_owned(),
            mismatch_class: Some("wrong_principal"),
        };
    }
    if worker_jail_active() && attempt.is_none() {
        // Only the rerun carrying a worker's approved escape grant may leave
        // the sandbox. A host-tier request without it keeps the native refusal.
        return worker_jail_refusal("the command asked to leave the sandbox");
    }
    if task_kind == SandboxTaskKind::BashPty {
        return SpawnPlan::Refused {
            code: "sandbox_unavailable",
            message: windows_mxc::INTERACTIVE_UNSUPPORTED.to_owned(),
            mismatch_class: None,
        };
    }
    match attempt
        .ok_or(EscalationRefusal::DigestMismatch)
        .and_then(|attempt| {
            let mut store = ctx.escalation_grants().inner_lock();
            let grant = store.check_and_consume(principal, attempt, Instant::now())?;
            let command = verify_invocation(grant.digest, attempt)?;
            Ok(launch::VerifiedInvocation::new(
                attempt,
                grant.shell.kind,
                command,
            ))
        }) {
        Ok(invocation) => SpawnPlan::WindowsHost(invocation),
        Err(refusal) => escalation_refused(refusal),
    }
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;
    use crate::sandbox_spawn::policy_fixture::SandboxFixture;

    #[test]
    fn windows_mxc_worker_escape_requires_card_approval_and_cannot_replay() {
        let ctx = SandboxFixture::new(crate::config::Config::default());
        let principal = AuthenticatedPrincipal::FirstParty;
        let root = PathBuf::from(r"C:\project");
        let shell_path = PathBuf::from(r"C:\Program Files\PowerShell\7\pwsh.exe");
        let shell = PinnedShell {
            path: shell_path.clone(),
            selector: BashShell::Powershell,
            kind: launch::ShellKind::PowerShell,
        };
        let invocation = HostEscalationAttempt {
            grant_id: String::new(),
            command: b"pwd".to_vec(),
            root: root.clone(),
            cwd: root.clone(),
            shell_path,
            environment: ChildEnvironment::new(),
        };
        let grant_id =
            with_worker_jail(true, || mint(&ctx, &principal, &invocation, shell).unwrap());
        let attempt = HostEscalationAttempt {
            grant_id,
            ..invocation
        };

        let denied = with_worker_jail(true, || {
            resolve(
                &ctx,
                &principal,
                SandboxTaskKind::BashForeground,
                Some(&attempt),
            )
        });
        assert_eq!(denied.refusal_mismatch_class(), Some("wrong_principal"));

        with_worker_jail(true, || {
            crate::sandbox_spawn::sandbox_escape::approve_worker_grant(&ctx, &attempt.grant_id)
        });
        let approved = with_worker_jail(true, || {
            resolve(
                &ctx,
                &principal,
                SandboxTaskKind::BashForeground,
                Some(&attempt),
            )
        });
        assert!(matches!(approved, SpawnPlan::WindowsHost(_)));
        // With sign-ins switched on, this command must still start.
        assert!(!approved.takes_local_delivery());
        let replay = with_worker_jail(true, || {
            resolve(
                &ctx,
                &principal,
                SandboxTaskKind::BashForeground,
                Some(&attempt),
            )
        });
        assert_eq!(replay.refusal_mismatch_class(), Some("consumed"));
    }
}
