use super::{BashWaitCancel, BindTrust, DispatchPathMetrics, RouteIdentity};
use crate::subc::consent::sandbox_escape;
use crate::subc::program_door_cards::QueuedDoorCards;
use aft_db::local_secret::cards::AuthorizationStamp;
use aft_engine::context::AppContext;
use aft_engine::local_secret::program_door::decision::CardAnswer;
use aft_engine::local_secret::program_door::queue::{Ask, GrantContext, SudoOptions};
use aft_engine::local_secret::program_door::CallApproval;
use aft_engine::secret::EligibilityForm;
use serde_json::Value;
use std::path::Path;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::runtime::Handle;

pub(super) struct Admission {
    transport: Arc<dyn crate::subc::ConsentTransport>,
    scope: AuthorizationStamp,
    session: String,
    runtime: Handle,
    connection: super::PersistentCancelSignal,
    route: super::PersistentCancelSignal,
}

impl Admission {
    /// Discover the provider before entering the project executor. The actual
    /// shell launch checks local execution and the resolved sandbox again.
    pub(super) fn discover(
        ctx: &AppContext,
        identity: Option<&RouteIdentity>,
        trust: &BindTrust,
        worker: bool,
        arguments: &Value,
        cancel: &BashWaitCancel,
        metrics: &DispatchPathMetrics,
    ) -> Option<Self> {
        let identity = identity?;
        let args = arguments.get("params").unwrap_or(arguments);
        if worker
            || !ctx.is_daemon_mode()
            || !matches!(trust, BindTrust::FirstParty)
            || aft_engine::sandbox_spawn::principal_requires_strict(&identity.spawn_principal)
            || args.get("runon").is_some_and(|value| !value.is_null())
            || args.get("pty").and_then(Value::as_bool) == Some(true)
            || sandbox_escape::argument(arguments).is_some_and(|value| !value.is_null())
            || cancel.connection.is_cancelled()
            || cancel.route.is_cancelled()
        {
            return None;
        }
        let (scopes, form) = crate::subc::secret_consent::call_scopes(identity).ok()?;
        if !matches!(
            form,
            EligibilityForm::DirectHead | EligibilityForm::BoundCodemode
        ) {
            return None;
        }
        let Some(transport) = sandbox_escape::card_transport() else {
            unavailable(metrics, "no consent transport");
            return None;
        };
        let runtime = Handle::current();
        if !offered_lately(metrics) {
            let supported = runtime.block_on(async {
                tokio::select! {
                    result = tokio::time::timeout(Duration::from_millis(500), transport.offers_sandbox_escape()) => result.unwrap_or(false),
                    _ = cancel.cancelled() => false,
                }
            });
            if !supported {
                if !cancel.connection.is_cancelled() && !cancel.route.is_cancelled() {
                    unavailable(metrics, "approvals provider not available");
                }
                return None;
            }
            *lock(metrics) = Some(Instant::now());
        }
        let owner = identity
            .run_owner
            .as_ref()
            .map_or(identity, |run| &run.owner_route);
        Some(Self {
            transport,
            scope: AuthorizationStamp::from(scopes.authorization.stamp()),
            session: owner.session.clone(),
            runtime,
            connection: cancel.connection.clone(),
            route: cancel.route.clone(),
        })
    }

    pub(super) fn bind(
        self,
        ctx: &AppContext,
        root: &Path,
        metrics: &DispatchPathMetrics,
    ) -> Option<CallApproval> {
        if self.connection.is_cancelled() || self.route.is_cancelled() {
            return None;
        }
        let Some(db) = ctx.db() else {
            unavailable(metrics, "no database");
            return None;
        };
        let sudo = SudoOptions::for_call(
            aft_engine::local_secret::setting::enabled(&ctx.config()),
            Some(root.to_owned()),
            Some(db.clone()),
        );
        let grants = Arc::new(GrantContext {
            db: db.clone(),
            revoke_gate: ctx.app().grant_revoke_gate().clone(),
            project_root: root.to_owned(),
            project: ctx.project_permission_lookup(root),
        });
        let cards = QueuedDoorCards {
            transport: self.transport,
            scope: self.scope,
            project_root: root.to_owned(),
            session: self.session,
            db: Arc::downgrade(&db),
            runtime: self.runtime,
        }
        .ask();
        let ask: Ask = Arc::new(move |card, slot| {
            let connection = self.connection.clone();
            let route = self.route.clone();
            let answer = cards(card, slot);
            Box::pin(async move {
                tokio::select! {
                    biased;
                    _ = connection.cancelled() => CardAnswer::Unavailable,
                    _ = route.cancelled() => CardAnswer::Unavailable,
                    answer = answer => answer,
                }
            })
        });
        Some(CallApproval { ask, sudo, grants })
    }
}

/// Every shell command of a main agent asks whether cards are possible, so a
/// positive answer holds for a while. If the approvals service goes away within
/// that time, the card fails and the program is refused like any unavailable one.
const OFFER_HOLDS: Duration = Duration::from_secs(60);

fn lock(metrics: &DispatchPathMetrics) -> std::sync::MutexGuard<'_, Option<Instant>> {
    metrics
        .program_door_offered
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn offered_lately(metrics: &DispatchPathMetrics) -> bool {
    lock(metrics).is_some_and(|at| at.elapsed() < OFFER_HOLDS)
}

fn unavailable(metrics: &DispatchPathMetrics, reason: &'static str) {
    if !metrics
        .program_door_unavailable_logged
        .swap(true, Ordering::Relaxed)
    {
        tracing::warn!(
            reason,
            "Program door unavailable; commands keep their existing sandbox policy."
        );
    }
}
