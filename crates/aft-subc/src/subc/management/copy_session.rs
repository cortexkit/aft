use std::path::Path;
use std::sync::Arc;

use serde_json::{json, Value};
use subc_protocol::{ErrorBody, Principal};

use super::super::{
    send_provider_error, send_reliable_writer_frame, App, DispatchPathMetrics, Frame, FrameType,
    ResponseTaskGuard, SubcError, WriterSender,
};
use crate::agent_data::copy_session::{copy, Error, Request};
use crate::agent_data::native::NativeStores;
use crate::agent_data::transport::EntorhinalRegistry;
use crate::subc::app_causes;
use cortexkit_causes::{Cause, Started};

fn handle(
    principal: Option<&Principal>,
    body: Option<Value>,
    stores: impl FnOnce() -> Result<NativeStores, Error>,
) -> Result<Value, ErrorBody> {
    if !matches!(principal, Some(Principal::Reserved { module_id }) if module_id == "prefrontal") {
        return Err(log_refusal(ErrorBody::new(
            "not_allowed",
            "Only prefrontal may copy session history.",
        )));
    }
    let request = body
        .and_then(|mut body| body.get_mut("params").map(Value::take))
        .unwrap_or(Value::Null);
    let request: Request = serde_json::from_value(request).map_err(|error| {
        let body = ErrorBody::new(
            "invalid_params",
            "Expected request_key, from, to, and folder.",
        );
        crate::slog_warn!(
            "agent_data.copy_session: {}: {} (decode: {})",
            body.code,
            body.message,
            decode_category(&error)
        );
        body
    })?;
    request.validate().map_err(refusal)?;
    let done = stores()
        .and_then(|stores| copy(&stores, request))
        .map_err(refusal)?;
    Ok(json!({ "done": done }))
}

fn refusal(error: Error) -> ErrorBody {
    let before_copy = |body, definition| {
        app_causes::with_error(body, app_causes::make(definition).with_started(Started::NO))
    };
    let body = match error {
        Error::Invalid(message) => ErrorBody::new("invalid_params", message),
        Error::Conflict => ErrorBody::new(
            "request_key_conflict",
            "This request key was used for a different copy.",
        ),
        Error::Busy => before_copy(
            ErrorBody::new("busy", "Session history is busy; retry the copy."),
            app_causes::CHAT_BUSY,
        ),
        Error::AgentBoundary => before_copy(
            ErrorBody::new(
                "agent_boundary",
                "Cannot copy history across agent namespaces.",
            ),
            app_causes::UNDO_HISTORY_OF_ANOTHER_FONSO,
        ),
        Error::TargetNotEmpty => before_copy(
            ErrorBody::new(
                "target_not_empty",
                "The target session already has history.",
            ),
            app_causes::UNDO_HISTORY_EXISTS,
        ),
        Error::Unavailable(detail) => {
            return unavailable(
                detail,
                app_causes::make(app_causes::UNDO_HISTORY_UNCONFIRMED)
                    .with_started(Started::UNKNOWN),
            )
        }
        Error::UnavailableBeforeCopy(detail) => {
            return unavailable(
                detail,
                app_causes::make(app_causes::UNDO_HISTORY_UNCONFIRMED).with_started(Started::NO),
            )
        }
        Error::Database(error) => {
            return unavailable(
                &error,
                cortexkit_store::sqlite_error_cause(&error, "aft").with_started(Started::NO),
            )
        }
        Error::DatabaseLock(detail) => {
            return unavailable(
                &detail,
                cortexkit_store::StoreError::Backend(detail.clone())
                    .cause("aft")
                    .with_started(Started::NO),
            )
        }
        Error::SessionOwnedByAnotherAgent(detail) => {
            return unavailable(
                detail,
                app_causes::make(app_causes::UNDO_HISTORY_OF_ANOTHER_FONSO)
                    .with_started(Started::NO),
            )
        }
    };
    log_refusal(body)
}

fn unavailable(detail: impl std::fmt::Display, cause: Cause) -> ErrorBody {
    let body = ErrorBody::new("unavailable", "Session history could not be copied.");
    crate::slog_warn!(
        "agent_data.copy_session: {}: {}: {detail}",
        body.code,
        body.message
    );
    app_causes::with_error(body, cause)
}

fn log_refusal(body: ErrorBody) -> ErrorBody {
    crate::slog_warn!("agent_data.copy_session: {}: {}", body.code, body.message);
    body
}

fn decode_category(error: &serde_json::Error) -> String {
    let message = error.to_string();
    for (prefix, category) in [
        ("unknown field `", "unknown field"),
        ("missing field `", "missing field"),
        ("duplicate field `", "duplicate field"),
        ("unknown variant `", "unknown variant"),
    ] {
        if let Some(name) = message
            .strip_prefix(prefix)
            .and_then(|s| s.split('`').next())
        {
            return format!("{category} `{}`", name.escape_default());
        }
    }
    for (prefix, category) in [
        ("unknown field ", "unknown field"),
        ("missing field ", "missing field"),
        ("duplicate field ", "duplicate field"),
        ("unknown variant ", "unknown variant"),
        ("invalid type:", "invalid type"),
        ("invalid value:", "invalid value"),
        ("invalid length ", "invalid length"),
    ] {
        if message.starts_with(prefix) {
            return category.to_owned();
        }
    }
    match error.classify() {
        serde_json::error::Category::Io => "I/O",
        serde_json::error::Category::Syntax => "syntax",
        serde_json::error::Category::Data => "data",
        serde_json::error::Category::Eof => "EOF",
    }
    .to_owned()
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
                let connection = app.subc_connection_file().ok_or_else(|| {
                    Error::UnavailableBeforeCopy("missing daemon connection".into())
                })?;
                Ok(NativeStores::new(
                    storage_root.clone(),
                    Arc::new(EntorhinalRegistry::for_aft(connection)),
                    app.db(),
                    app.history_boundary_for_transfer(&storage_root),
                    move |from, to| app.admit_history_transfer(&storage_root, from, to),
                ))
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
