use super::*;

/// The gh shim relay operation a management request names, if any.
pub(super) fn gh_relay_operation(frame: &Frame) -> Option<String> {
    serde_json::from_slice::<Value>(&frame.body)
        .ok()?
        .get("op")
        .and_then(Value::as_str)
        .filter(|operation| crate::gh_shim_relay::is_relay_operation(operation))
        .map(str::to_string)
}

/// The scope stamps of every bound tool route, for the gh shim relay. The shim
/// opens its own unscoped management route, so the scope a bot write may act
/// under is the one stamped on the tool route of the session that launched the
/// command; the relay finds that route by the session its ticket names.
pub(super) fn gh_relay_route_scopes(
    routes: &HashMap<RouteChannel, RouteIdentity>,
    speech: &Arc<crate::gh_shim_speech::service::Service>,
) -> crate::gh_shim_relay::RouteScopes {
    let mut scopes = crate::gh_shim_relay::RouteScopes::default();
    scopes.speech = Some(Arc::clone(speech));
    for (channel, identity) in routes {
        scopes.push(&identity.session, identity.scope.clone());
        scopes.push_origin(
            crate::gh_shim_speech::model::RouteOrigin {
                run_nonce: crate::gh_shim_speech::service::run_nonce()
                    .unwrap_or_default()
                    .into(),
                connection_generation: speech.generation(),
                channel: u32::from(channel.channel),
                epoch: u64::from(channel.epoch),
            },
            identity.scope.clone(),
        );
    }
    scopes
}
