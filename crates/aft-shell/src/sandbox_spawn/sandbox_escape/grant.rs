use super::super::*;
use super::EscapeCardApproval;

#[allow(clippy::too_many_arguments)]
pub fn mint_host_escalation_grant(
    ctx: &dyn SandboxHost,
    principal: &AuthenticatedPrincipal,
    command: &[u8],
    root: &Path,
    cwd: &Path,
    shell_path: &Path,
    environment: &ChildEnvironment,
    storage_dir: &Path,
    session_id: &str,
) -> Result<String, String> {
    mint_host_escape_card(
        ctx,
        principal,
        command,
        root,
        cwd,
        shell_path,
        environment,
        storage_dir,
        session_id,
        |_| None,
    )
}

#[allow(clippy::too_many_arguments)]
pub fn mint_host_escape_card(
    ctx: &dyn SandboxHost,
    principal: &AuthenticatedPrincipal,
    command: &[u8],
    root: &Path,
    cwd: &Path,
    shell_path: &Path,
    environment: &ChildEnvironment,
    storage_dir: &Path,
    session_id: &str,
    analyze: impl FnOnce(
        &ChildEnvironment,
    ) -> Option<crate::bash_permissions::host_lane_analyzer::Analysis>,
) -> Result<String, String> {
    mint_host_escalation_grant_at(
        ctx,
        principal,
        command,
        root,
        cwd,
        shell_path,
        environment,
        storage_dir,
        session_id,
        Instant::now(),
        analyze,
    )
}

#[allow(clippy::too_many_arguments)]
pub(in crate::sandbox_spawn) fn mint_host_escalation_grant_at(
    ctx: &dyn SandboxHost,
    principal: &AuthenticatedPrincipal,
    command: &[u8],
    root: &Path,
    cwd: &Path,
    shell_path: &Path,
    environment: &ChildEnvironment,
    storage_dir: &Path,
    session_id: &str,
    now: Instant,
    analyze: impl FnOnce(
        &ChildEnvironment,
    ) -> Option<crate::bash_permissions::host_lane_analyzer::Analysis>,
) -> Result<String, String> {
    let task = crate::bash_background::persistence::allocate_task_layout(storage_dir, session_id)
        .map_err(|error| format!("failed to allocate escalation payload bundle: {error}"))?;
    let environment = task_payload_environment(&task, environment);
    let mut approval = EscapeCardApproval::at_mint();
    let pin_prefix: Arc<str> = match analyze(&environment) {
        Some(analysis) => {
            approval.programs = Some(analysis.programs);
            analysis.pin_prefix.into()
        }
        None => "".into(),
    };
    let prepared = match materialize_payload(
        crate::bash_background::persistence::ResolvedTask {
            paths: task.paths.clone(),
            dirs: task.dirs.clone(),
        },
        command,
        pin_prefix.as_bytes(),
        root,
        cwd,
        principal,
        shell_path,
        &environment,
    ) {
        Ok(prepared) => prepared,
        Err(error) => {
            let _ = crate::bash_background::persistence::delete_resolved_task(&task);
            return Err(error);
        }
    };
    let mut store = ctx.escalation_grants().inner_lock();
    let unclaimable = store.take_unclaimable_payloads(now);
    let grant_id = loop {
        let mut random = [0_u8; 16];
        getrandom::fill(&mut random)
            .map_err(|error| format!("failed to mint sandbox escalation grant: {error}"))?;
        let candidate = format!("esc_{}", hex_bytes(&random));
        if !store.grants.contains_key(&candidate) {
            break candidate;
        }
    };
    let grant = EscalationGrant {
        principal: principal.clone(),
        root: root.to_path_buf(),
        digest: prepared.0.digest,
        expires_at: now + ESCALATION_GRANT_TTL,
        consumed: false,
        escape_card: approval,
        refused: false,
        payload_reclaimed: false,
        session_dir: prepared.0.paths.session_dir.clone(),
        task_id: prepared.0.paths.task_id.clone(),
        provider_snapshot: None,
        pin_prefix,
    };
    store.grants.insert(grant_id.clone(), grant);
    drop(store);
    delete_unclaimable_payloads(unclaimable);
    Ok(grant_id)
}

/// Validate one consume attempt and mark the grant used. A refusal that uses
/// up the grant also marks it refused, so its payload bundle is reclaimed.

fn check_escalation_grant(
    store: &mut EscalationGrantStore,
    principal: &AuthenticatedPrincipal,
    attempt: &HostEscalationAttempt,
    now: Instant,
) -> Result<
    (
        blake3::Hash,
        PathBuf,
        String,
        Option<Arc<crate::shell_env_provider::PreflightLayout>>,
        Arc<str>,
    ),
    EscalationRefusal,
> {
    let Some(grant) = store.grants.get_mut(&attempt.grant_id) else {
        return Err(EscalationRefusal::DigestMismatch);
    };
    if grant.escape_card.approval_missing() {
        return Err(EscalationRefusal::WrongPrincipal);
    }
    if grant.consumed {
        return Err(EscalationRefusal::Consumed);
    }
    let refusal = if now >= grant.expires_at {
        Some(EscalationRefusal::Expired)
    } else if grant.principal != *principal {
        Some(EscalationRefusal::WrongPrincipal)
    } else if grant.root != attempt.root {
        Some(EscalationRefusal::DigestMismatch)
    } else {
        None
    };
    grant.consumed = true;
    grant.escape_card.programs = None;
    grant.escape_card.offer = None;
    let preflight = grant
        .provider_snapshot
        .take()
        .and_then(|snapshot| snapshot.preflight_layout);
    if let Some(refusal) = refusal {
        grant.refused = true;
        return Err(refusal);
    }
    Ok((
        grant.digest,
        grant.session_dir.clone(),
        grant.task_id.clone(),
        preflight,
        grant.pin_prefix.clone(),
    ))
}

pub(in crate::sandbox_spawn) fn consume_host_escalation_grant_at(
    ctx: &dyn SandboxHost,
    principal: &AuthenticatedPrincipal,
    attempt: &HostEscalationAttempt,
    now: Instant,
) -> Result<PreparedTask, EscalationRefusal> {
    let (digest, session_dir, task_id, preflight, pin_prefix) = {
        let mut store = ctx.escalation_grants().inner_lock();
        let checked = check_escalation_grant(&mut store, principal, attempt, now);
        let unclaimable = store.take_unclaimable_payloads(now);
        drop(store);
        delete_unclaimable_payloads(unclaimable);
        checked?
    };

    let task = crate::bash_background::persistence::resolve_uninitialized_task_layout(
        &session_dir,
        &task_id,
    )
    .map_err(|_| EscalationRefusal::DigestMismatch)?;
    let environment = task_payload_environment(&task, &attempt.environment);
    verify_payload(
        task,
        &attempt.command,
        pin_prefix.as_bytes(),
        &attempt.root,
        &attempt.cwd,
        principal,
        &attempt.shell_path,
        &environment,
        Some(digest),
        true,
    )
    .map(|prepared| {
        *prepared
            .0
            .provider_preflight
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = preflight;
        prepared
    })
    .map_err(|_| EscalationRefusal::DigestMismatch)
}
