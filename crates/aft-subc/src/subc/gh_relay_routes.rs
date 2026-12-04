use super::*;

/// Run the relay off-loop, retaining ownership of its terminal frame even when
/// cancellation or drain interrupts the provider wait.
#[allow(clippy::too_many_arguments)]
pub(super) fn spawn_gh_relay(
    tx: &WriterSender,
    frame: &Frame,
    relay: &Arc<crate::gh_shim_relay::GhRelay>,
    metrics: &Arc<DispatchPathMetrics>,
    first_party: bool,
    route_scopes: crate::gh_shim_relay::RouteScopes,
    requests: &gh_relay_wait::Requests,
    draining: bool,
) {
    let mut wait = requests.register(frame, draining);
    let tx = tx.clone();
    let frame = frame.clone();
    let relay = Arc::clone(relay);
    let metrics = Arc::clone(metrics);
    let speech_work = route_scopes
        .speech
        .as_ref()
        .map(|speech| speech.track_finalization());
    tokio::spawn(async move {
        let _speech_work = speech_work;
        let decoded = serde_json::from_slice::<Value>(&frame.body).unwrap_or(Value::Null);
        let operation = decoded
            .get("op")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        let params = decoded.get("params").cloned().unwrap_or_else(|| json!({}));
        let relay_log = |line: &str| log::info!("{line}");
        let relay_call = crate::gh_shim_relay::relay(
            &relay.transport,
            crate::gh_shim_relay::RelayCall {
                operation: &operation,
                params: &params,
                first_party,
                route_scopes: &route_scopes,
            },
            &relay_log,
        );
        let response = gh_relay_wait::terminal(&frame, &operation, &mut wait, relay_call).await;
        let Ok(response) = response else {
            return;
        };
        if let Err(error) =
            send_reliable_writer_frame(&tx, &metrics, response, "gh shim relay response").await
        {
            log::warn!("gh_shim relay: could not queue the reply: {error}");
        }
    });
}

/// The gh shim relay operation a management request names, if any.
pub(super) fn gh_relay_operation(frame: &Frame) -> Option<String> {
    serde_json::from_slice::<Value>(&frame.body)
        .ok()?
        .get("op")
        .and_then(Value::as_str)
        .filter(|operation| crate::gh_shim_relay::is_relay_operation(operation))
        .map(str::to_string)
}
