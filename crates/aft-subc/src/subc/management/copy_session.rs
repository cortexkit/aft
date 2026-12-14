use std::path::Path;
use std::sync::Arc;

use serde_json::{json, Value};
use subc_protocol::{ErrorBody, Principal};

use super::super::{
    send_provider_error, send_reliable_writer_frame, App, DispatchPathMetrics, Frame, FrameType,
    ResponseTaskGuard, SubcError, WriterSender,
};
use crate::agent_data::copy_session::{copy, Error};
use crate::agent_data::native::NativeStores;
use crate::agent_data::transport::EntorhinalRegistry;

fn handle(
    principal: Option<&Principal>,
    body: Option<Value>,
    stores: impl FnOnce() -> Result<NativeStores, Error>,
) -> Result<Value, ErrorBody> {
    if !matches!(principal, Some(Principal::Reserved { module_id }) if module_id == "prefrontal") {
        return Err(ErrorBody::new(
            "not_allowed",
            "Only prefrontal may copy session history.",
        ));
    }
    let request = body
        .and_then(|mut body| body.get_mut("params").map(Value::take))
        .unwrap_or(Value::Null);
    let request = serde_json::from_value(request).map_err(|_| {
        ErrorBody::new(
            "invalid_params",
            "Expected request_key, from, to, and folder.",
        )
    })?;
    let done = stores()
        .and_then(|stores| copy(&stores, request))
        .map_err(refusal)?;
    Ok(json!({ "done": done }))
}

fn refusal(error: Error) -> ErrorBody {
    match error {
        Error::Invalid(message) => ErrorBody::new("invalid_params", message),
        Error::Conflict => ErrorBody::new(
            "request_key_conflict",
            "This request key was used for a different copy.",
        ),
        Error::Busy => ErrorBody::new("busy", "Session history is busy; retry the copy."),
        Error::TargetNotEmpty => ErrorBody::new(
            "target_not_empty",
            "The target session already has history.",
        ),
        Error::Unavailable(detail) => {
            log::warn!("agent_data.copy_session: {detail}");
            ErrorBody::new("unavailable", "Session history could not be copied.")
        }
    }
}

pub(in crate::subc) fn spawn(
    tx: &WriterSender,
    frame: &Frame,
    metrics: &Arc<DispatchPathMetrics>,
    principal: Option<Principal>,
    body: Option<Value>,
    app: &Arc<App>,
    storage_root: &Path,
) {
    let (tx, metrics, frame, app) = (tx.clone(), metrics.clone(), frame.clone(), app.clone());
    let storage_root = storage_root.to_path_buf();
    let guard = ResponseTaskGuard::new(&metrics);
    tokio::spawn(async move {
        let _guard = guard;
        let result = tokio::task::spawn_blocking(move || {
            handle(principal.as_ref(), body, || {
                let connection = app
                    .subc_connection_file()
                    .ok_or_else(|| Error::Unavailable("missing daemon connection".into()))?;
                Ok(NativeStores {
                    storage_root,
                    registry: Arc::new(EntorhinalRegistry::for_aft(connection)),
                    database: app.db(),
                })
            })
        })
        .await
        .unwrap_or_else(|error| Err(refusal(Error::Unavailable(error.to_string()))));
        if let Err(error) = send(&tx, &metrics, &frame, result).await {
            log::warn!("agent_data.copy_session reply: {error}");
        }
    });
}

async fn send(
    tx: &WriterSender,
    metrics: &DispatchPathMetrics,
    frame: &Frame,
    result: Result<Value, ErrorBody>,
) -> Result<(), SubcError> {
    let body = match result {
        Ok(body) => body,
        Err(error) => return send_provider_error(tx, metrics, frame, error).await,
    };
    let response = Frame::build_with_version(
        frame.header.ver,
        FrameType::Response,
        frame.header.flags,
        frame.header.channel,
        frame.header.epoch,
        frame.header.corr,
        serde_json::to_vec(&body).map_err(SubcError::Json)?,
    )
    .map_err(SubcError::FrameBuild)?;
    send_reliable_writer_frame(tx, metrics, response, "copy session response").await
}

#[cfg(test)]
mod tests;
