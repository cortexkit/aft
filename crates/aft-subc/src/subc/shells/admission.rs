use super::wire::{ListParams, OutputParams, WatchParams, MAX_CHUNK_BYTES};
use crate::subc::{ManagementAdmission, ManagementIdentity};
use serde::Deserialize;
use serde_json::Value;
use subc_protocol::{ErrorBody, Principal};

pub(super) const OPERATIONS: [&str; 4] =
    ["shells.list", "shells.watch", "shells.output", "aft.status"];

pub fn is_request(body: &Value) -> bool {
    method(body).is_some_and(|method| OPERATIONS.contains(&method))
}

fn method(body: &Value) -> Option<&str> {
    body.get("method")
        .or_else(|| body.get("op"))
        .and_then(Value::as_str)
}

// Only log known operation names, never request-supplied strings.
pub(super) fn operation(body: &Value) -> &'static str {
    match method(body) {
        Some("shells.list") => "shells.list",
        Some("shells.watch") => "shells.watch",
        Some("shells.output") => "shells.output",
        Some("aft.status") => "aft.status",
        _ => "unknown",
    }
}

pub fn caller_kind(identity: &ManagementIdentity) -> &'static str {
    match identity.harness.as_deref() {
        Some(harness) if harness.starts_with("fed-phone:") => "phone",
        Some(harness) if harness.starts_with("fed-sim:") => "simulator",
        // A desktop app reaching this computer from another one.
        Some(harness) if harness.starts_with("fed-app:") => "remote-app",
        _ => "desktop",
    }
}

pub(super) fn log_refusal(op: &'static str, error: &ErrorBody) {
    crate::slog_info!("shells/v1 refusal: op={} code={}", op, error.code);
}

pub fn operator_refusal(body: &Value) -> ErrorBody {
    let error = operator_required();
    log_refusal(operation(body), &error);
    error
}

/// A federated agent must not inherit the authority of the person's paired devices.
pub fn federated_operator(
    principal: Option<&Principal>,
    harness: Option<&str>,
    scoped: bool,
) -> bool {
    !scoped
        && matches!(principal, Some(Principal::Reserved { module_id }) if module_id == "callosum")
        && harness.is_some_and(|h| {
            h.starts_with("fed-phone:") || h.starts_with("fed-sim:") || h.starts_with("fed-app:")
        })
}

pub fn admit_operator(
    identity: &ManagementIdentity,
    method: &'static str,
) -> Result<(), ErrorBody> {
    if matches!(identity.principal, Some(Principal::Direct)) {
        return identity.require_desktop_operator(method);
    }
    let scoped = identity.scope.is_some()
        || matches!(identity.admission, ManagementAdmission::ProjectFree { .. });
    if federated_operator(
        identity.principal.as_ref(),
        identity.harness.as_deref(),
        scoped,
    ) {
        Ok(())
    } else {
        Err(operator_required())
    }
}

pub fn operator_required() -> ErrorBody {
    super::wire::error(
        "shells_operator_required",
        "shells operations require an operator route",
    )
}

pub(super) fn invalid(message: impl Into<String>) -> ErrorBody {
    ErrorBody::new("invalid_params", message)
}

pub enum Request {
    List(ListParams),
    Watch(WatchParams),
    Output(OutputParams),
    Status { agent_ids: Option<Vec<String>> },
}

pub fn admit(identity: &ManagementIdentity, body: &Value) -> Result<Request, ErrorBody> {
    admit_operator(identity, operation(body))?;
    let params = body
        .get("params")
        .filter(|v| !v.is_null())
        .cloned()
        .unwrap_or_else(|| serde_json::json!({}));
    fn parse<T: serde::de::DeserializeOwned>(params: Value) -> Result<T, ErrorBody> {
        serde_json::from_value(params).map_err(|error| invalid(error.to_string()))
    }
    match method(body) {
        Some("shells.list") => Ok(Request::List(parse(params)?)),
        Some("shells.watch") => Ok(Request::Watch(parse(params)?)),
        Some("shells.output") => {
            let output: OutputParams = parse(params)?;
            if output.task_id.is_empty() {
                return Err(invalid("shells.output needs a task_id"));
            }
            if output
                .ansi
                .as_deref()
                .is_some_and(|ansi| !["strip", "keep"].contains(&ansi))
            {
                return Err(invalid("ansi must be strip or keep"));
            }
            if output
                .max_chunk_bytes
                .is_some_and(|bytes| bytes < 64 || bytes > MAX_CHUNK_BYTES)
            {
                return Err(invalid("max_chunk_bytes must be between 64 and 65536"));
            }
            Ok(Request::Output(output))
        }
        Some("aft.status") => {
            #[derive(Deserialize)]
            #[serde(deny_unknown_fields)]
            struct Params {
                agent_ids: Option<Vec<String>>,
            }
            let params: Params = parse(params)?;
            Ok(Request::Status {
                agent_ids: params.agent_ids,
            })
        }
        _ => Err(invalid("unknown shells operation")),
    }
}
