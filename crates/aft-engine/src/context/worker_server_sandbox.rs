//! Joins language servers to the worker's shell sandbox. The language-server
//! code knows only `ServerSandbox`, and the sandbox code knows no servers.

use std::path::PathBuf;
use std::sync::{Arc, Weak};

use aft_shell::sandbox_spawn::{
    effective_sandbox_mode, principal_requires_strict, with_worker_jail, AuthenticatedPrincipal,
};

use super::AppContext;
use crate::config::SandboxMode;
use crate::lsp::server_start::{ConfinedLaunch, ServerLaunch, ServerSandbox, ServerStart};

/// The worker whose call started the server. The server keeps this policy for
/// its whole life, whoever uses it later.
struct WorkerServerSandbox {
    ctx: Weak<AppContext>,
    checkout: Option<PathBuf>,
    #[cfg_attr(not(unix), allow(dead_code))]
    principal: AuthenticatedPrincipal,
    #[cfg_attr(not(unix), allow(dead_code))]
    session: Option<crate::log_ctx::SessionContext>,
    #[cfg_attr(not(unix), allow(dead_code))]
    scope: Option<crate::access_policy::CallScope>,
    #[cfg_attr(not(unix), allow(dead_code))]
    grants_denial: Option<crate::access_policy::ScopeGrantsDenial>,
}

impl ServerSandbox for WorkerServerSandbox {
    fn excluded_programs(&self) -> Option<PathBuf> {
        // The Windows sandbox runs only shell commands so far.
        self.checkout.clone().filter(|_| cfg!(windows))
    }

    #[cfg(unix)]
    fn confine(&self, launch: &ServerLaunch<'_>) -> Result<Option<ConfinedLaunch>, String> {
        use aft_shell::sandbox_spawn::{server_command, ServerProgram};
        let ctx = self
            .ctx
            .upgrade()
            .ok_or_else(|| "the project was closed".to_owned())?;
        let _scope = crate::access_policy::scope_guard(self.scope.clone());
        let _grants = crate::access_policy::scope_grants_guard(self.grants_denial);
        let (command, folders) = crate::log_ctx::with_context(self.session.clone(), || {
            server_command(
                &*ctx,
                &self.principal,
                &ServerProgram {
                    program: launch.program,
                    args: launch.args,
                    env: launch.env,
                    reads: launch.reads,
                },
            )
        })?;
        Ok(Some(ConfinedLaunch {
            command,
            lease: Box::new(folders),
        }))
    }

    #[cfg(not(unix))]
    fn confine(&self, launch: &ServerLaunch<'_>) -> Result<Option<ConfinedLaunch>, String> {
        if self.ctx.strong_count() == 0 {
            return Err("the project was closed".into());
        }
        let program = std::path::Path::new(launch.program);
        let inside = self.checkout.as_deref().is_none_or(|checkout| {
            crate::lsp::server_start::lies_in(
                program,
                &crate::path_identity::canonicalize_normalized(checkout),
            )
        });
        if inside {
            return Err(format!("{} is inside the checkout", program.display()));
        }
        Ok(None)
    }
}

impl AppContext {
    /// The owning handle of this context, empty until it is registered.
    pub(super) fn weak_handle(&self) -> Weak<Self> {
        self.status_emitter
            .context
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// How language servers start for a call of `principal`. `worker` says
    /// that the call comes from a worker's session.
    pub fn server_start_for(
        &self,
        principal: &AuthenticatedPrincipal,
        worker: bool,
    ) -> ServerStart {
        if principal_requires_strict(principal) {
            return ServerStart::Refused;
        }
        let level = || with_worker_jail(true, || effective_sandbox_mode(self, principal));
        if !worker || level() == SandboxMode::Off {
            return ServerStart::Person;
        }
        ServerStart::Confined(Arc::new(WorkerServerSandbox {
            ctx: self.weak_handle(),
            checkout: self.config().project_root.clone(),
            principal: principal.clone(),
            session: match principal {
                AuthenticatedPrincipal::RouteBind {
                    session_id,
                    harness,
                    ..
                } => Some(crate::log_ctx::SessionContext::new(
                    session_id.clone(),
                    Some(harness),
                )),
                AuthenticatedPrincipal::FirstParty => crate::log_ctx::current_context(),
            },
            scope: crate::access_policy::current_scope(),
            grants_denial: crate::access_policy::scope_grants_denial(),
        }))
    }
}
