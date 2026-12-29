use super::super::*;
use super::{EscapeCardApproval, OfferBasis, ProgramOfferRefusal};
use crate::bash_background::persistence::{self, ResolvedTask};
use crate::bash_permissions::host_lane_analyzer::Analysis;
use aft_db::db::saved_authority::SavedAuthority;

/// A finished analysis and the saved authority it was worked out from. The
/// card may offer to save the programs only while that authority is unchanged.
pub type CardProof = (Result<Analysis, ProgramOfferRefusal>, Arc<SavedAuthority>);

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
    analyze: impl FnOnce(&ChildEnvironment) -> Option<CardProof>,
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
    analyze: impl FnOnce(&ChildEnvironment) -> Option<CardProof>,
) -> Result<String, String> {
    let payload = EscapePayload::prepare(storage_dir, session_id, environment)?;
    let proof = analyze(payload.environment());
    payload
        .prepare_card_at(principal, command, root, cwd, shell_path, proof, now)?
        .bind(ctx)
}

/// Owns an unbound task layout and its final environment. If coverage fails,
/// dropping the payload removes the layout without issuing a token.
pub struct EscapePayload {
    task: Option<ResolvedTask>,
    environment: ChildEnvironment,
    retained_image: bool,
}

impl EscapePayload {
    pub fn prepare(
        storage_dir: &Path,
        session_id: &str,
        base: &ChildEnvironment,
    ) -> Result<Self, String> {
        let task = persistence::allocate_task_layout(storage_dir, session_id)
            .map_err(|error| format!("failed to allocate escalation payload bundle: {error}"))?;
        let environment = task_payload_environment(&task, base);
        Ok(Self {
            task: Some(task),
            environment,
            retained_image: false,
        })
    }

    pub fn retain_image_for_analysis(&mut self) -> Result<(), String> {
        // PATH analysis must see the actual retained shim. An absent shim
        // could make it resolve a program that the task image later shadows.
        crate::pinned_executable::with_task_image(self.task_io(), || ())
            .map_err(|error| format!("failed to retain task startup image: {error}"))?;
        self.retained_image = true;
        Ok(())
    }

    pub fn environment(&self) -> &ChildEnvironment {
        &self.environment
    }

    pub fn task_io(&self) -> &Path {
        &self
            .task
            .as_ref()
            .expect("an unbound escape owns its layout")
            .paths
            .io_dir
    }

    /// Write the payload of a card that waits for the person's answer.
    /// `proof` names the programs the card may offer to save.
    #[allow(clippy::too_many_arguments)]
    pub fn prepare_card(
        self,
        principal: &AuthenticatedPrincipal,
        command: &[u8],
        root: &Path,
        cwd: &Path,
        shell_path: &Path,
        proof: Option<CardProof>,
    ) -> Result<PreparedGrant, String> {
        self.prepare_card_at(
            principal,
            command,
            root,
            cwd,
            shell_path,
            proof,
            Instant::now(),
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn prepare_card_at(
        self,
        principal: &AuthenticatedPrincipal,
        command: &[u8],
        root: &Path,
        cwd: &Path,
        shell_path: &Path,
        proof: Option<CardProof>,
        now: Instant,
    ) -> Result<PreparedGrant, String> {
        if self.retained_image {
            return Err("a new escape card must not hold an analysis image".into());
        }
        let mut approval = EscapeCardApproval::at_mint();
        let pin_prefix = proof.map_or_else(String::new, |(analysis, saved)| {
            let (programs, pin_prefix) = match analysis {
                Ok(analysis) => (Ok(analysis.programs), analysis.pin_prefix),
                Err(reason) => (Err(reason), String::new()),
            };
            approval.programs = Some(OfferBasis { programs, saved });
            pin_prefix
        });
        self.materialize(
            principal, command, root, cwd, shell_path, now, approval, pin_prefix,
        )
    }

    /// Write the payload of a launch that saved programs already cover.
    pub fn prepare_list_match(
        self,
        principal: &AuthenticatedPrincipal,
        command: &[u8],
        root: &Path,
        cwd: &Path,
        shell_path: &Path,
        analysis: Analysis,
    ) -> Result<PreparedGrant, String> {
        let mut approval = EscapeCardApproval::at_mint();
        approval.approved_escape_card = true;
        approval.retained_image = self.retained_image;
        let pin_prefix = crate::bash_background::escape_output::launch_prefix(analysis.pin_prefix);
        self.materialize(
            principal,
            command,
            root,
            cwd,
            shell_path,
            Instant::now(),
            approval,
            pin_prefix,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn materialize(
        self,
        principal: &AuthenticatedPrincipal,
        command: &[u8],
        root: &Path,
        cwd: &Path,
        shell_path: &Path,
        now: Instant,
        approval: EscapeCardApproval,
        pin_prefix: String,
    ) -> Result<PreparedGrant, String> {
        let task = self
            .task
            .as_ref()
            .expect("an unbound escape owns its layout");
        let prepared = materialize_payload(
            ResolvedTask {
                paths: task.paths.clone(),
                dirs: task.dirs.clone(),
            },
            command,
            pin_prefix.as_bytes(),
            root,
            cwd,
            principal,
            shell_path,
            &self.environment,
        )?;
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
            pin_prefix: pin_prefix.into(),
        };
        Ok(PreparedGrant {
            payload: self,
            grant: Some(grant),
            now,
            unclaimable: Vec::new(),
        })
    }
}

/// A written and verified payload that no token can launch yet. Dropping it
/// unbound removes the payload.
pub struct PreparedGrant {
    payload: EscapePayload,
    grant: Option<EscalationGrant>,
    now: Instant,
    unclaimable: Vec<(PathBuf, String)>,
}

impl PreparedGrant {
    /// Issue the one-shot token. This only changes memory, so a caller whose
    /// analysis depends on saved authority can hold the owning database lock
    /// from its last check of that authority through this call: a revoke then
    /// cannot commit in between. Payloads that expired meanwhile are deleted
    /// when this value drops; drop it after releasing the lock.
    pub fn bind(&mut self, ctx: &dyn SandboxHost) -> Result<String, String> {
        let mut store = ctx.escalation_grants().inner_lock();
        let grant_id = store.mint_id()?;
        let grant = self.grant.take().ok_or("the escape is already bound")?;
        self.unclaimable = store.take_unclaimable_payloads(self.now);
        store.grants.insert(grant_id.clone(), grant);
        // The token owns the payload from here.
        self.payload.task = None;
        Ok(grant_id)
    }
}

impl Drop for PreparedGrant {
    fn drop(&mut self) {
        delete_unclaimable_payloads(std::mem::take(&mut self.unclaimable));
    }
}

impl Drop for EscapePayload {
    fn drop(&mut self) {
        if let Some(task) = self.task.take() {
            let _ = persistence::delete_resolved_task(&task);
        }
    }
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
        Option<ProviderApprovalSnapshot>,
        Arc<str>,
        bool,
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
    let snapshot = grant.provider_snapshot.take();
    if let Some(refusal) = refusal {
        grant.refused = true;
        return Err(refusal);
    }
    Ok((
        grant.digest,
        grant.session_dir.clone(),
        grant.task_id.clone(),
        snapshot,
        grant.pin_prefix.clone(),
        grant.escape_card.retained_image,
    ))
}

pub(in crate::sandbox_spawn) fn consume_host_escalation_grant_at(
    ctx: &dyn SandboxHost,
    principal: &AuthenticatedPrincipal,
    attempt: &HostEscalationAttempt,
    now: Instant,
) -> Result<PreparedTask, EscalationRefusal> {
    let (digest, session_dir, task_id, snapshot, pin_prefix, retained_image) = {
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
    .and_then(|prepared| {
        #[cfg(target_os = "linux")]
        let mut prepared = prepared;
        // A one-time card can wait minutes for a decision. Create its image only
        // after approval and payload verification, not while the card is pending.
        if !retained_image {
            crate::pinned_executable::with_task_image(&prepared.0.paths.io_dir, || ())
                .map_err(|error| format!("failed to retain task startup image: {error}"))?;
        }
        if let Some(mut snapshot) = snapshot {
            *prepared
                .0
                .provider_preflight
                .lock()
                .unwrap_or_else(|e| e.into_inner()) = snapshot.preflight_layout.take();
            #[cfg(target_os = "linux")]
            snapshot.apply_run_once_session(
                &mut Arc::get_mut(&mut prepared.0)
                    .expect("freshly verified payload")
                    .environment,
            );
        }
        Ok(prepared)
    })
    .map_err(|_| EscalationRefusal::DigestMismatch)
}
