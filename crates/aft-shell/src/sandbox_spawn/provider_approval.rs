use super::{
    delete_unclaimable_payloads, sweep_provider_temp_layouts, AuthenticatedPrincipal,
    ChildEnvironment, EscalationGrantState, SandboxHost,
};
use crate::shell_env_provider::PreflightLayout;
use std::collections::HashMap;
use std::sync::{Arc, Weak};
use std::time::Instant;

#[derive(Debug, Clone)]
pub struct ProviderApprovalSnapshot {
    pub input: HashMap<String, String>,
    pub environment: ChildEnvironment,
    pub failure: Option<String>,
    pub preflight_layout: Option<Arc<PreflightLayout>>,
    #[cfg(target_os = "linux")]
    run_once_session: Option<RunOnceSession>,
}

impl ProviderApprovalSnapshot {
    pub fn new(
        input: HashMap<String, String>,
        environment: ChildEnvironment,
        failure: Option<String>,
        preflight_layout: Option<Arc<PreflightLayout>>,
    ) -> Self {
        Self {
            input,
            environment,
            failure,
            preflight_layout,
            #[cfg(target_os = "linux")]
            run_once_session: None,
        }
    }

    /// Freeze the daemon's session for the card, not for a saved-program match.
    #[cfg(target_os = "linux")]
    pub fn with_daemon_session(mut self) -> Self {
        use crate::bash_background::scope_start::SESSION_KEYS;
        self.run_once_session = Some(RunOnceSession {
            values: SESSION_KEYS.map(|key| std::env::var_os(key)),
            approved: false,
        });
        self
    }

    #[cfg(target_os = "linux")]
    pub(super) fn approve_run_once(&mut self) {
        if let Some(session) = &mut self.run_once_session {
            session.approved = true;
        }
    }

    #[cfg(target_os = "linux")]
    pub(super) fn apply_run_once_session(self, environment: &mut ChildEnvironment) {
        use crate::bash_background::scope_start::SESSION_KEYS;
        use std::ffi::OsStr;
        if let Some(session) = self.run_once_session.filter(|session| session.approved) {
            // Only these daemon values may extend the verified host launch
            // environment. Absence also wins over a request or provider value.
            for (key, value) in SESSION_KEYS.into_iter().zip(session.values) {
                match value {
                    Some(value) => environment.insert(key.into(), value),
                    None => environment.remove(OsStr::new(key)),
                };
            }
        }
    }
}

#[cfg(target_os = "linux")]
#[derive(Clone)]
struct RunOnceSession {
    values: [Option<std::ffi::OsString>; 2],
    approved: bool,
}

#[cfg(target_os = "linux")]
impl std::fmt::Debug for RunOnceSession {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("RunOnceSession")
            .finish_non_exhaustive()
    }
}

pub fn save_provider_approval(ctx: &dyn SandboxHost, id: &str, snapshot: ProviderApprovalSnapshot) {
    let mut store = ctx.escalation_grants().inner_lock();
    if let Some(grant) = store.grants.get_mut(id) {
        grant.provider_snapshot = Some(snapshot);
    }
    if !store.provider_timer_running {
        store.provider_timer_running = true;
        let owner = Arc::downgrade(ctx.escalation_grants());
        std::thread::spawn(move || provider_grant_expiry_timer(owner));
    }
}

// A cancelled approval prompt sends no denial event. Expire its frozen state
// without requiring a later request; a weak owner never keeps a context alive.
fn provider_grant_expiry_timer(owner: Weak<EscalationGrantState>) {
    loop {
        let next = {
            let Some(owner) = owner.upgrade() else {
                return;
            };
            let mut store = owner.inner_lock();
            let payloads = store.take_unclaimable_payloads(Instant::now());
            let next = store
                .grants
                .values()
                .filter(|grant| grant.provider_snapshot.is_some())
                .map(|grant| grant.expires_at)
                .min();
            if next.is_none() {
                store.provider_timer_running = false;
            }
            drop(store);
            delete_unclaimable_payloads(payloads);
            let _ = sweep_provider_temp_layouts();
            next
        };
        let Some(next) = next else {
            return;
        };
        std::thread::sleep(next.saturating_duration_since(Instant::now()));
    }
}

pub fn frozen_provider_approval(
    ctx: &dyn SandboxHost,
    id: &str,
    principal: &AuthenticatedPrincipal,
    input: &HashMap<String, String>,
) -> Option<ProviderApprovalSnapshot> {
    let store = ctx.escalation_grants().inner_lock();
    let grant = store.grants.get(id)?;
    if grant.consumed || grant.expires_at <= Instant::now() || grant.principal != *principal {
        return None;
    }
    grant
        .provider_snapshot
        .as_ref()
        .filter(|snapshot| snapshot.input == *input)
        .cloned()
}
