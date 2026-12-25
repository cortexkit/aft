//! GitHub shim and attribution wiring for an attached AFT module.

use super::*;
use crate::gh_shim::switched_on;

pub(super) fn route_scopes(
    routes: &HashMap<RouteChannel, RouteIdentity>,
    speech: &speech_startup::Readiness,
    storage_dir: &Path,
) -> crate::gh_shim_relay::RouteScopes {
    let (service, starting) = speech.snapshot();
    let mut scopes = route_scopes_with_speech(routes, service, starting, speech.generation());
    scopes.speech_startup_store = starting.then(|| storage_dir.join("aft.db"));
    scopes
}

/// The relay's own management route is unscoped. Only the tool route stamped
/// for the session that launched a command can supply that command's scope.
pub(super) fn route_scopes_with_speech(
    routes: &HashMap<RouteChannel, RouteIdentity>,
    speech: Option<Arc<crate::gh_shim_speech::service::Service>>,
    starting: bool,
    generation: &str,
) -> crate::gh_shim_relay::RouteScopes {
    let mut scopes = crate::gh_shim_relay::RouteScopes::default();
    scopes.speech = speech;
    scopes.speech_starting = starting;
    for (channel, identity) in routes {
        scopes.push(&identity.session, identity.scope.clone());
        scopes.push_origin(
            crate::gh_shim_speech::model::RouteOrigin {
                run_nonce: crate::gh_shim_speech::service::run_nonce()
                    .unwrap_or_default()
                    .into(),
                connection_generation: generation.into(),
                channel: u32::from(channel.channel),
                epoch: u64::from(channel.epoch),
            },
            identity.scope.clone(),
        );
    }
    scopes
}

/// Prepare the gh shim and commit attribution for this daemon connection.
pub(super) fn attach(
    a0: A0Egress,
    connection_file: &Path,
    app: &Arc<App>,
    storage_dir: &Path,
) -> A0Egress {
    aft_engine::agent_child_env::coauthor::install(
        connection_file.to_path_buf(),
        app,
        storage_dir.join("aft.db"),
    );
    a0.with_gh_shim_use(switched_on::attach(connection_file))
}

pub(super) fn speech_launch_seed(
    identity: &RouteIdentity,
    route: RouteChannel,
    control: Option<&Arc<readiness::DaemonControl>>,
    routes: &HashMap<RouteChannel, RouteIdentity>,
) -> Option<super::speech_startup::Launch> {
    use crate::gh_shim_speech::model::{LaunchAuthority, RouteOrigin};
    let lifecycle = identity.scope.clone()?;
    let worker_parent = identity.run_owner.as_ref().and_then(|owner| {
        matches!(owner.kind, codemode::RunKind::Worker { .. })
            .then_some(owner.owner_route.scope.as_ref())
            .flatten()
    });
    let heads = routes.values().filter_map(|route| route.scope.as_ref());
    let coauthor_agent =
        aft_engine::agent_child_env::coauthor::agent_id(&lifecycle, worker_parent, heads)
            .map(str::to_owned);
    let origin = |channel: RouteChannel| {
        control.and_then(|control| {
            Some(RouteOrigin {
                run_nonce: crate::gh_shim_speech::service::run_nonce()?.into(),
                connection_generation: format!("{:p}", Arc::as_ptr(control)),
                channel: u32::from(channel.channel),
                epoch: u64::from(channel.epoch),
            })
        })
    };
    let launch = if let Some(owner) = &identity.run_owner {
        if matches!(owner.kind, codemode::RunKind::Worker { .. }) {
            Err(crate::gh_shim_speech::Refusal::new(
                crate::gh_shim_speech::Code::AuthorityUnavailable,
                "owner_unresolved",
            ))
        } else {
            owner
                .owner_route
                .scope
                .clone()
                .ok_or_else(|| {
                    crate::gh_shim_speech::Refusal::new(
                        crate::gh_shim_speech::Code::AuthorityUnavailable,
                        "owner_unresolved",
                    )
                })
                .and_then(|head| {
                    LaunchAuthority::codemode(
                        head,
                        lifecycle.clone(),
                        origin(route),
                        owner.owner_route_channel.and_then(origin),
                    )
                })
        }
    } else {
        LaunchAuthority::classic(lifecycle.clone(), origin(route))
    };
    Some(super::speech_startup::Launch {
        seed: crate::gh_shim_speech::service::LaunchSeed {
            launch,
            lifecycle: Some(lifecycle),
            coauthor_agent,
            session: identity.session.clone(),
            harness: identity.harness.clone(),
            project_root: identity.project_root.display().to_string(),
        },
        readiness: control.and_then(|control| control.speech.get().cloned()),
    })
}
